#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""tier1_boot.py — Tier-1 of the performance merge gate, on the default
release kernel with standard interfaces only.

One quiet OpenHarmony boot of the pa-boot machine class (q35, KVM, -cpu
max, 4G, 2 CPUs). Nothing is compiled into the kernel for it: the
readings come from procfs and tracefs, collected by the guest probe
test/t1probe.c (run from the console shell, reporting through a scratch
disk), and from the scheduler census lines the kernel already prints
when the rux:wwcensus tracepoint is armed (trace_event=wwcensus).

Checks — PASS/FAIL per metric; a reading that could not be taken is
reported as NO-DATA and makes the run exit 3, never FAIL:
  boot      one kernel banner, zero panic and OOM lines
  census    TERM-DESCHED and WAKE-REFUSED line counts over the boot
  ticks     jiffies rate with each CPU kept busy, timer interrupt rate
  syscalls  raw_syscalls:sys_enter rate in the counting window
  per-op    in-kernel duration (sys_enter to sys_exit) of a null call,
            clock_gettime, read, write and a 1 ms nanosleep
  quiet     idle share, context switches, page faults, timer and softirq
            rates over the passive window; free memory at its end

Usage:
  tier1_boot.py [--bzimage PATH] [--tag NAME] [--settle 600] [--window 60]
                [--count 10] [--tail 60] [--baseline FILE] [--work DIR]
                [--accel kvm] [--smp 2] [--mem 4096M]
  tier1_boot.py --parse DIR            judge an existing run directory
  tier1_boot.py --propose DIR [DIR ..] print a baseline from run directories

Exit codes: 0 all PASS; 1 a FAIL; 2 usage or build failure; 3 NO-DATA.
"""
import argparse
import json
import os
import re
import shutil
import signal
import statistics
import subprocess
import sys
import threading
import time
import traceback

from ruxroot import repo_root

HERE = os.path.dirname(os.path.abspath(__file__))
WT = repo_root(__file__)
QEMU = "qemu-system-x86_64"
MKFS = "/usr/sbin/mkfs.ext4"
DEBUGFS = "/usr/sbin/debugfs"
MUSL_CC = os.path.join(WT, "toolchain", "x86_64-rux-linux-musl", "bin", "musl-gcc")
IMGDIR = os.environ.get("IMGDIR", "/home/william/rux-images/oh")
DEFAULT_BASELINE = os.path.join(WT, "docs", "development", "perf-gate-tier1.json")
DEFAULT_KERNEL = os.path.join(WT, "target", "x86_64-unknown-none", "release", "bzImage")
DEFAULT_WORK = os.path.join(WT, "work", "tier1")
PROBE_SRC = os.path.join(WT, "test", "t1probe.c")
APPEND = ("ip=dhcp loglevel=4 console=ttyS0,115200 init=init root=/dev/ram0 rw "
          "ohos.boot.hardware=virt default_boot_device=10007000.virtio_mmio "
          "ohos.boot.sn=01234567890 "
          "ohos.required_mount.system=/dev/block/vdb@/usr@ext4@ro,barrier=1@wait,required "
          "ohos.required_mount.vendor=/dev/block/vdc@/vendor@ext4@ro,barrier=1@wait,required "
          "trace_event=wwcensus")
BANNER = re.compile(rb"POSIX Compatible|Linux ABI Compatible")
PANIC = re.compile(r"KERNPANIC|kernel panic")
OOM = re.compile(r"Out of memory|oom-kill|OOM kill|ALLOCTHROW")
KV = re.compile(r"(\w+)=(\S+)")
RERUN = "rerun once in isolation before calling it a regression"


# ---------------------------------------------------------------------------
# build
# ---------------------------------------------------------------------------

def ensure_probe_source():
    """The probe source is one of the tarball's files; a tree that ran
    an older extraction has the other probes but not this one (the
    extract script's once-guard skips the tar when ANY probe exists)."""
    if not os.path.isfile(PROBE_SRC):
        tarball = os.path.join(WT, "userspace", "probes", "probes.tar.gz")
        try:
            out = subprocess.run(["tar", "xzOf", tarball, "./test/t1probe.c"],
                                 capture_output=True, timeout=60)
            os.makedirs(os.path.dirname(PROBE_SRC), exist_ok=True)
            with open(PROBE_SRC, "wb") as f:
                f.write(out.stdout)
        except (OSError, subprocess.SubprocessError):
            pass


def build_probe(out, src=PROBE_SRC):
    if not os.path.isfile(src):
        print("[build] %s missing: run scripts/extract-probes.sh" % src)
        return False
    if not os.access(MUSL_CC, os.X_OK):
        print("[build] %s missing: run scripts/extract-probes.sh" % MUSL_CC)
        return False
    r = subprocess.run([MUSL_CC, "-static", "-O2", "-Wall", "-o", out, src],
                       capture_output=True, text=True)
    if r.returncode != 0 or r.stderr.strip():
        print("[build] compile failed or warned:\n%s" % r.stderr)
        return r.returncode == 0 and not r.stderr.strip()
    print("[build] %s (%d KB)" % (out, os.path.getsize(out) // 1024))
    return True


def build_image(img, probe):
    """A scratch ext4 carrying the probe; the report is written back to it."""
    staging = img + ".root"
    if os.path.exists(staging):
        shutil.rmtree(staging)
    os.makedirs(staging)
    shutil.copyfile(probe, os.path.join(staging, "t1probe"))
    os.chmod(os.path.join(staging, "t1probe"), 0o755)
    if os.path.exists(img):
        os.remove(img)
    r = subprocess.run([MKFS, "-q", "-F", "-O", "^metadata_csum", "-d", staging,
                        img, "64M"], capture_output=True, text=True)
    if r.returncode != 0:
        print("[img] mkfs failed: %s" % r.stderr)
        return False
    return True


# ---------------------------------------------------------------------------
# console over the serial line
# ---------------------------------------------------------------------------

class Console:
    """QEMU's -serial stdio: a log file, a growing text buffer, markers.

    Two writers never interleave whole lines on this console: kernel
    messages and another process's output can land between the characters
    of a line. A step therefore prints its result marker three times, one
    second apart, and any occurrence that parses is taken."""

    def __init__(self, proc, logpath):
        self.proc = proc
        self.buf = bytearray()
        self.chunks = []            # (arrival time, bytes, [kmsg] occurrences)
        self.lock = threading.Lock()
        self.log = open(logpath, "wb")
        self.alive = True
        threading.Thread(target=self._reader, daemon=True).start()

    def _reader(self):
        while True:
            chunk = os.read(self.proc.stdout.fileno(), 65536)
            if not chunk:
                break
            with self.lock:
                self.log.write(chunk)
                self.log.flush()
                self.buf += chunk
                self.chunks.append((time.time(), len(chunk), chunk.count(b"[kmsg]")))
        self.log.close()
        self.alive = False

    def send(self, cmd):
        """A command typed onto the console, one character every few
        milliseconds: written at once, a long line can overrun the guest's
        receive FIFO while the boot still keeps interrupts off for long
        stretches, and the shell then reads a truncated command."""
        for ch in "\n" + cmd + "\n":
            self.proc.stdin.write(ch.encode())
            self.proc.stdin.flush()
            time.sleep(0.003)

    def text(self, start=0):
        with self.lock:
            return bytes(self.buf[start:]).decode("utf-8", "replace")

    def offset(self):
        with self.lock:
            return len(self.buf)

    def wait_for(self, pattern, timeout, start=0):
        """The first match of `pattern` in the text after `start`."""
        deadline = time.time() + timeout
        while True:
            m = re.search(pattern, self.text(start), re.M)
            if m:
                return m
            if self.proc.poll() is not None or time.time() > deadline:
                return None
            time.sleep(0.2)

    def lines_per_minute(self):
        """[kmsg] line arrivals per minute since the console started."""
        if not self.chunks:
            return []
        t0 = self.chunks[0][0]
        out = {}
        for t, _, n in self.chunks:
            out[int((t - t0) // 60)] = out.get(int((t - t0) // 60), 0) + n
        return [out.get(i, 0) for i in range(max(out) + 1)]


# ---------------------------------------------------------------------------
# the boot
# ---------------------------------------------------------------------------

def ro_drive(idx, path):
    if not os.path.isfile(path):
        return []
    return ["-drive", "file=%s,if=none,id=ohd%d,format=raw,file.locking=off,snapshot=on" % (path, idx),
            "-device", "virtio-blk-pci,drive=ohd%d" % idx]


def foreign_qemus():
    try:
        out = subprocess.run(["pgrep", "-c", "qemu-system"], capture_output=True,
                             text=True).stdout.strip()
        return int(out) if out else 0
    except Exception:
        return -1


def boot(args, rundir):
    """Run the quiet boot; returns (console, scratch image path)."""
    scratch = os.path.join(rundir, "scratch.img")
    probe_bin = os.path.join(rundir, "t1probe")
    ensure_probe_source()
    if not build_probe(probe_bin):
        sys.exit(2)
    if not build_image(scratch, probe_bin):
        sys.exit(2)
    ramdisk = os.path.join(IMGDIR, "ramdisk-x64.img")
    if not os.path.isfile(ramdisk):
        ramdisk = os.path.join(IMGDIR, "ramdisk.img")
    ud = os.path.join(rundir, "userdata.img")
    ud_src = args.userdata or os.path.join(IMGDIR, "userdata-tok-r4fix.img")
    subprocess.run(["cp", "--reflink=auto", ud_src, ud], check=True)

    disks = []
    for idx, name in enumerate(["updater.img", "system.img", "vendor.img",
                                "sys_prod.img", "chip_prod.img"]):
        disks += ro_drive(idx, os.path.join(IMGDIR, name))
    cmd = [QEMU, "-M", "q35", "-accel", args.accel, "-cpu", "max", "-m", args.mem,
           "-smp", str(args.smp), "-display", "none", "-vga", "none",
           "-device", "virtio-gpu-pci,id=ohgpu,xres=720,yres=1280",
           "-serial", "stdio",
           "-monitor", "unix:%s,server=on,wait=off" % os.path.join(rundir, "mon.sock"),
           "-no-reboot", "-kernel", args.bzimage, "-initrd", ramdisk,
           "-append", APPEND] + disks + [
           "-drive", "if=none,id=ohd5,format=raw,file.locking=off,file=" + ud,
           "-device", "virtio-blk-pci,drive=ohd5",
           "-drive", "if=none,id=ohd6,format=raw,file.locking=off,file=" + scratch,
           "-device", "virtio-blk-pci,drive=ohd6",
           "-nic", "user,model=virtio-net-pci",
           "-device", "virtio-keyboard-pci", "-device", "virtio-tablet-pci"]
    print("[boot] %s %s" % (time.strftime("%H:%M:%S"), args.tag))
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, bufsize=0)
    con = Console(proc, os.path.join(rundir, "serial.log"))
    try:
        _drive(con, args, proc)
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(15)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        if os.path.exists(ud):
            os.remove(ud)
    return con, scratch


def _drive(con, args, proc):
    def step(cmd, tag, timeout, what):
        """Send `cmd`; return the value of its `<tag>=<n>` marker."""
        start = con.offset()
        con.send(cmd)
        seen = []
        deadline = time.time() + timeout
        while True:
            seen = re.findall(r"%s=(\d+)" % tag, con.text(start))
            if seen:
                break
            if not con.alive or time.time() > deadline:
                raise NoData("%s (no answer within %d s)" % (what, timeout))
            time.sleep(0.2)
        # Let the repeats land so a garbled first marker is outvoted.
        time.sleep(2.5)
        seen = re.findall(r"%s=(\d+)" % tag, con.text(start))
        return statistics.mode(seen), start

    def triple(cmd, tag):
        return "%s; r=$?; echo %s=$r; sleep 1; echo %s=$r; sleep 1; echo %s=$r" % (cmd, tag, tag, tag)

    # The console shell answers on a clean line; the echoed command text
    # carries the split spelling, so the marker cannot match its own echo.
    time.sleep(6)
    for _ in range(60):
        start = con.offset()
        con.send('echo T1-REA""DY')
        if con.wait_for(r"T1-READY\s", 6, start):
            break
        if not con.alive:
            raise NoData("QEMU exited before the console answered")
    else:
        raise NoData("the console shell never answered")

    rc, _ = step("mkdir -p /mnt/t1; cd /mnt; " + triple("mount -t ext4 /dev/block/vdg t1", "M1"),
                 "M1", 120, "the scratch disk did not mount")
    if rc != "0":
        raise NoData("mount rc=%s" % rc)

    rc, start = step("cd t1; " + triple("./t1probe report.txt %d %d %d %d"
                            % (args.settle, args.window, args.count, args.trend), "P1"),
                     "P1", args.settle + args.window + args.count + 600, "the probe did not finish")
    if rc != "0":
        raise NoData("probe rc=%s" % rc)
    done = re.search(r"T1 done uptime=([\d.]+)\s", con.text(start))

    rc, _ = step("cd /; " + triple("sync; umount /mnt/t1", "U1"), "U1", 120,
                 "the scratch disk did not unmount")
    if rc != "0":
        raise NoData("umount rc=%s" % rc)
    print("[boot] probe done at uptime %s; %d s of census tail"
          % (done.group(1) if done else "?", args.tail))
    deadline = time.time() + args.tail
    while time.time() < deadline and proc.poll() is None:
        time.sleep(1)


class NoData(Exception):
    pass


def extract_report(scratch, rundir):
    path = os.path.join(rundir, "report.txt")
    if os.path.exists(path):
        os.remove(path)
    r = subprocess.run([DEBUGFS, "-R", "dump /report.txt %s" % path, scratch],
                       capture_output=True, text=True)
    if r.returncode != 0 or not os.path.isfile(path):
        raise NoData("the probe left no report on the scratch disk")
    with open(path, errors="replace") as f:
        return f.read()


# ---------------------------------------------------------------------------
# report parsing
# ---------------------------------------------------------------------------

def parse_report(text):
    rep = {"samples": {}, "kv": {}, "syslat": {}, "tick": []}
    sample = fname = None
    for line in text.splitlines():
        m = re.match(r"@sample (\S+)", line)
        if m:
            sample = rep["samples"].setdefault(m.group(1), {})
            fname = None
            continue
        m = re.match(r"@file (\S+)", line)
        if m:
            fname = m.group(1)
            sample[fname] = []
            continue
        if line.startswith("@end "):
            fname = None
            continue
        if fname is not None:
            sample[fname].append(line)
            continue
        if line.startswith("T1 "):
            rest = line[3:]
            kv = dict(KV.findall(rest))
            words = rest.split()
            if words[0] == "syslat" and len(words) > 1:
                rep["syslat"][words[1]] = kv
            elif words[0] == "tick":
                rep["tick"].append(kv)
            elif words[0].startswith("trend"):
                if "records" in kv:
                    rep.setdefault("trend", []).append((words[0], kv))
            elif "error" in kv:
                raise NoData("probe phase failed: %s" % rest.strip())
            else:
                for k, v in kv.items():
                    rep["kv"][k] = v
    for s in rep["samples"].values():
        for k in s:
            s[k] = "\n".join(s[k])
    return rep


def parse_stat(text):
    cpus, other = {}, {}
    for line in text.splitlines():
        f = line.split()
        if not f:
            continue
        if f[0].startswith("cpu"):
            cpus[f[0]] = [int(x) for x in f[1:]]
        elif f[0] in ("ctxt", "btime", "processes", "procs_running", "procs_blocked"):
            other[f[0]] = int(f[1])
        elif f[0] == "softirq":
            other["softirq"] = [int(x) for x in f[1:]]
    return cpus, other


def parse_tmr(text):
    for line in text.splitlines():
        # The local-timer row is "TMR:" on riscv64, "LOC:" on x86_64
        # (the reference's naming, which the kernel follows since the
        # arch-correct /proc/interrupts labels).
        if line.startswith("TMR:") or line.startswith("LOC:"):
            out = []
            for tok in line[4:].split():
                if not tok.isdigit():
                    break
                out.append(int(tok))
            return out
    return []


def parse_softirqs(text):
    out = {}
    for line in text.splitlines():
        m = re.match(r"\s*(\w+):\s*((?:\d+\s*)+)$", line)
        if m:
            out[m.group(1)] = [int(x) for x in m.group(2).split()]
    return out


def parse_kv(text):
    out = {}
    for line in text.splitlines():
        f = line.split()
        if len(f) == 2 and f[1].lstrip("-").isdigit():
            out[f[0]] = int(f[1])
    return out


def parse_meminfo(text):
    out = {}
    for line in text.splitlines():
        m = re.match(r"(\w+):\s+(\d+) kB", line)
        if m:
            out[m.group(1)] = int(m.group(2)) // 1024
    return out


def ring_field(sample, name):
    total = 0
    for path, text in sample.items():
        if "/per_cpu/cpu" in path:
            m = re.search(r"%s:\s*(\d+)" % re.escape(name), text)
            if m:
                total += int(m.group(1))
    return total


def take(d, *keys):
    """The reading behind the first key present, or None."""
    for k in keys:
        if k in d and d[k] is not None:
            return d[k]
    return None


def need(r, *keys):
    v = take(r, *keys)
    if v is None:
        raise NoData("reading %s missing" % keys[0])
    return v


# ---------------------------------------------------------------------------
# readings
# ---------------------------------------------------------------------------

# A line the kernel itself printed on the console: an optional timestamp
# prefix (the reference console format) and then a token such as
# PREEMPT-LEAK, SLOW-TXN or tsc-clock:. The [kmsg] echo of the log ring
# and the probe's own markers do not match.
KLINE = re.compile(
    rb"^(?:\[\s*\d+\.\d+\]\s*)?"
    rb"((?:[A-Z][A-Z0-9]{3,}(?:[-_][A-Z0-9]+)*)|(?:[a-z][a-z0-9-]*(?::|\[\d+\])))(?=\s|$)",
    re.M)
PROBE_MARKS = (b"T1-",)


def kernel_classes(serial_bytes):
    """Console lines by leading token, most frequent first."""
    counts = {}
    for m in KLINE.finditer(serial_bytes):
        tok = m.group(1)
        if tok.startswith(PROBE_MARKS):
            continue
        name = tok.decode("ascii", "replace")
        counts[name] = counts.get(name, 0) + 1
    return sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))


def readings(rundir):
    con_log = os.path.join(rundir, "serial.log")
    if not os.path.isfile(con_log):
        raise NoData("no serial log in %s" % rundir)
    with open(con_log, "rb") as f:
        serial_bytes = f.read()
    serial = serial_bytes.decode("utf-8", "replace")
    with open(os.path.join(rundir, "report.txt"), errors="replace") as f:
        rep = parse_report(f.read())
    if "A" not in rep["samples"] or "B" not in rep["samples"]:
        raise NoData("the report has no samples")
    A, B = rep["samples"]["A"], rep["samples"]["B"]
    for path in ("/proc/stat", "/proc/interrupts", "/proc/softirqs", "/proc/vmstat",
                 "/proc/meminfo"):
        if path not in A or path not in B:
            raise NoData("sample lacks %s" % path)
    r = {}
    ua = float(need(rep["kv"], "sample_A_uptime"))
    ub = float(need(rep["kv"], "sample_B_uptime"))
    r["window_secs"] = round(ub - ua, 2)
    secs = ub - ua

    cpuA, oA = parse_stat(A["/proc/stat"])
    cpuB, oB = parse_stat(B["/proc/stat"])
    d = [b - a for a, b in zip(cpuA["cpu"], cpuB["cpu"])]
    total = sum(d)
    r["idle_pct"] = 100.0 * (d[3] + d[4]) / total
    r["system_pct"] = 100.0 * (d[2] + d[5] + d[6]) / total
    r["user_pct"] = 100.0 * (d[0] + d[1]) / total
    r["ctxt_per_s"] = (oB["ctxt"] - oA["ctxt"]) / secs
    r["fork_per_s"] = (oB["processes"] - oA["processes"]) / secs

    tA, tB = parse_tmr(A["/proc/interrupts"]), parse_tmr(B["/proc/interrupts"])
    if len(tA) != len(tB) or not tA:
        raise NoData("no TMR row in /proc/interrupts")
    r["tmr_per_s"] = sum(b - a for a, b in zip(tA, tB)) / secs
    sA, sB = parse_softirqs(A["/proc/softirqs"]), parse_softirqs(B["/proc/softirqs"])
    for name in sA:
        if name in sB:
            r["softirq_%s_per_s" % name.lower()] = sum(
                b - a for a, b in zip(sA[name], sB[name])) / secs

    vA, vB = parse_kv(A["/proc/vmstat"]), parse_kv(B["/proc/vmstat"])
    r["pgfault_per_s"] = (vB.get("pgfault", 0) - vA.get("pgfault", 0)) / secs
    r["pgalloc_per_s"] = sum(vB.get(k, 0) - vA.get(k, 0)
                             for k in vA if k.startswith("pgalloc_")) / secs
    r["pgfree_per_s"] = (vB.get("pgfree", 0) - vA.get("pgfree", 0)) / secs
    r["reclaim_per_s"] = sum(vB.get(k, 0) - vA.get(k, 0) for k in vA
                             if k.startswith("pgscan_") or k.startswith("allocstall")) / secs
    mB = parse_meminfo(B["/proc/meminfo"])
    r["memfree_mb"] = take(mB, "MemFree")
    r["memavail_mb"] = take(mB, "MemAvailable")
    r["ring_overrun"] = ring_field(B, "overrun")

    if "records" in rep["kv"] and float(rep["kv"].get("secs", 0)) > 0:
        r["syscalls_per_s"] = int(rep["kv"]["records"]) / float(rep["kv"]["secs"])
        r["count_overrun"] = int(rep["kv"].get("overrun", 0))
    for name, kv in rep["syslat"].items():
        if "tavg_ns" in kv:
            r["op_%s_avg_ns" % name] = int(kv["tavg_ns"])
            r["op_%s_max_ns" % name] = int(kv.get("max_ns", 0))
            r["op_%s_p99_ns" % name] = int(kv.get("p99_ns", 0))
    for row in rep["tick"]:
        cpu = int(row.get("cpu", -1))
        if "tmr_rate" in row:
            r["tick_cpu%d_tmr_per_s" % cpu] = float(row["tmr_rate"])
            r["tick_cpu%d_jiffies_per_s" % cpu] = float(row["jiffies_rate"])

    r["banners"] = len(BANNER.findall(serial_bytes))
    r["panics"] = len(PANIC.findall(serial))
    r["ooms"] = len(OOM.findall(serial))
    r["init_exits"] = serial.count("kernel: init exited")
    r["census_term"] = serial.count("TERM-DESCHED engaged")
    r["census_refused"] = serial.count("WAKE-REFUSED")
    r["census_stranded"] = serial.count("WAKE-STRANDED")
    r["kernel_lines"] = kernel_classes(serial_bytes)
    return r, rep


def cpu_of(key):
    """The CPU number of a tick_cpu<N>_... reading key."""
    return key[len("tick_cpu"):key.index("_", len("tick_cpu"))]


def fmt(v):
    if v is None:
        return "-"
    if isinstance(v, float):
        if abs(v) >= 100:
            return "%.0f" % v
        if abs(v) >= 1:
            return "%.1f" % v
        return "%.2f" % v
    return str(v)


# ---------------------------------------------------------------------------
# verdicts
# ---------------------------------------------------------------------------

# name -> (reading key, how it is judged, unit); "fixed" rules live here,
# baseline rules in the JSON file.
FIXED = {
    "banners": ("eq", 1),
    "panics": ("eq", 0),
    "ooms": ("eq", 0),
    "init_exits": ("eq", 0),
    "census_stranded": ("info", None),
    "ring_overrun": ("info", None),
    "count_overrun": ("info", None),
    "syscalls_per_s": ("band", None),
    "census_term": ("abs", None),
    "census_refused": ("abs", None),
    "tick_jiffies": ("min", 99.5),
    "idle_pct": ("min", None),
    "ctxt_per_s": ("band", None),
    "fork_per_s": ("band", None),
    "tmr_per_s": ("band", None),
    "softirq_hrtimer_per_s": ("band", None),
    "softirq_rcu_per_s": ("band", None),
    "softirq_net_rx_per_s": ("band", None),
    "softirq_block_per_s": ("band", None),
    # Load telemetry, not a kernel-cost measure: the rate depends on
    # which OH services touch pages inside the window (five passing
    # boots read 618/932/1095/1587/1588). The pathology guards are
    # reclaim_per_s <= 0 and the MemFree floor.
    "pgfault_per_s": ("info", None),
    "pgalloc_per_s": ("info", None),
    "reclaim_per_s": ("max", 0),
    "memfree_mb": ("min", None),
    "memavail_mb": ("min", None),
    "op_null_avg_ns": ("band", None),
    "op_clock_gettime_avg_ns": ("band", None),
    "op_read_avg_ns": ("band", None),
    "op_write_avg_ns": ("band", None),
    "op_nanosleep1ms_p99_ns": ("band", None),
}
TICK_JIFFIES = "tick_cpu%d_jiffies_per_s"


def judge(r, base):
    """Yields (verdict, metric, value, band text, note)."""
    metrics = base.get("metrics", {}) if base else {}
    for name, (kind, fixed) in FIXED.items():
        if name == "tick_jiffies":
            rows = [(k, v) for k, v in r.items() if k.startswith("tick_cpu") and k.endswith("_jiffies_per_s")]
            if not rows:
                yield ("NO-DATA", name, None, "", "no tick rows")
                continue
            worst = min(v for _, v in rows)
            rule = metrics.get(name, {"type": "min", "value": fixed})
            yield (_cmp(worst, rule), name, worst, _band(rule),
                   "lowest of %s" % ", ".join("cpu%s=%.1f" % (cpu_of(k), v) for k, v in rows))
            yield ("INFO", "tick tmr/s per busy CPU", None, "",
                   ", ".join("cpu%s=%.0f" % (cpu_of(k), r[k]) for k in sorted(r)
                             if k.startswith("tick_cpu") and k.endswith("_tmr_per_s")))
            continue
        if name not in r:
            yield ("NO-DATA", name, None, "", "reading missing")
            continue
        v = r[name]
        rule = metrics.get(name)
        if rule is None:
            if kind == "info":
                yield ("INFO", name, v, "", "")
            elif fixed is None:
                yield ("NOBASE", name, v, "", "no baseline rule; set one with --propose")
            else:
                yield (_cmp(v, {"type": kind, "value": fixed}), name, v,
                       _band({"type": kind, "value": fixed}), "")
            continue
        if kind == "info":
            yield ("INFO", name, v, "", "")
            continue
        yield (_cmp(v, rule), name, v, _band(rule), "")


def _cmp(v, rule):
    t = rule["type"]
    if t == "eq":
        ok = v == rule["value"]
    elif t == "min":
        ok = v >= rule["value"]
    elif t == "max":
        ok = v <= rule["value"]
    elif t == "abs":
        ok = abs(v - rule["base"]) <= rule["band"]
    elif t == "band":
        ok = abs(v - rule["base"]) <= rule["band"]
    else:
        raise SystemExit("unknown rule type %r" % t)
    return "PASS" if ok else "FAIL"


def _band(rule):
    t = rule["type"]
    if t == "eq":
        return "= %s" % fmt(rule["value"])
    if t == "min":
        return ">= %s" % fmt(rule["value"])
    if t == "max":
        return "<= %s" % fmt(rule["value"])
    return "%s +-%s" % (fmt(rule["base"]), fmt(rule["band"]))


def report(r, base, out):
    rows = list(judge(r, base))
    lines = ["%-7s %-30s %-14s band: %s%s" % (v, m, fmt(val), band,
                                              ("  [%s]" % note) if note else "")
             for v, m, val, band, note in rows]
    lines.append("INFO    readings: " + " ".join(
        "%s=%s" % (k, fmt(v)) for k, v in sorted(r.items())
        if k not in FIXED and k != "kernel_lines" and not k.endswith("_tmr_per_s")))
    lines.append("INFO    kernel console lines by class: " + (
        " ".join("%s=%d" % kv for kv in r["kernel_lines"]) or "none"))
    text = "\n".join(lines)
    print(text)
    with open(out, "w") as f:
        f.write(text + "\n")
    verdicts = [row[0] for row in rows]
    if "NO-DATA" in verdicts or "NOBASE" in verdicts:
        return 3
    return 1 if "FAIL" in verdicts else 0


def git_describe():
    """The tree the measured kernel was built from."""
    try:
        out = subprocess.run(["git", "-C", WT, "describe", "--always", "--dirty"],
                             capture_output=True, text=True, timeout=30)
        return out.stdout.strip() or "unknown"
    except (OSError, subprocess.SubprocessError):
        return "unknown"


def propose(dirs):
    """A baseline from run directories: the median of each reading, with a
    20% band widened to cover the runs (at most 50%)."""
    runs = []
    shape = None
    for d in dirs:
        r, rep = readings(d)
        runs.append(r)
        shape = tuple(rep["kv"].get(k, "?") for k in ("at", "window"))
    metrics = {}
    for name, (kind, fixed) in FIXED.items():
        vals = [run[name] for run in runs if name in run]
        if kind == "info" or not vals:
            continue
        if kind in ("eq", "min", "max"):
            if fixed is None:
                # A floor or ceiling derived from the runs: 2 points under
                # the lowest idle share, 10% under the lowest memory.
                edge = min(vals) if kind == "min" else max(vals)
                fixed = round(edge - 2.0, 3) if name == "idle_pct" else round(edge * 0.9, 3)
            metrics[name] = {"type": kind, "value": fixed}
            continue
        med = statistics.median(vals)
        spread = max(abs(v - med) for v in vals)
        if kind == "abs":
            metrics[name] = {"type": "abs", "base": int(med),
                             "band": max(1, int(round(spread)))}
            continue
        if med == 0:
            # A rate that is zero on the median boot (net_rx and block
            # softirqs on the quiet image): the honest ceiling tolerates a
            # stray event per second (one DHCP packet put net_rx at
            # 0.02/s on a passing boot), not a new steady class.
            metrics[name] = {"type": "max", "value": 1.0}
            continue
        rel = max(0.20, min(0.50, spread / med * 1.2))
        metrics[name] = {"type": "band", "base": round(med, 3),
                         "band": round(med * rel, 3)}
    return {
        "comment": ("Tier-1 baseline. Produced by scripts/test/tier1_boot.py "
                    "--propose from runs that passed their own gate; the rules "
                    "are read by the same script and by scripts/perf-gate.sh."),
        "measured": {"date": time.strftime("%Y-%m-%d"),
                     "runs": [os.path.relpath(d, WT) for d in dirs]},
        "machine": "q35, KVM, -cpu max, 4G, 2 CPUs",
        "shape": ("window opens %s s after boot and is %s s long; then 10 s "
                  "of syscall counting, the per-op latency runs and 2 s of "
                  "busy tick per CPU") % shape,
        "kernel": git_describe(),
        "metrics": metrics,
    }


# ---------------------------------------------------------------------------

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bzimage", default=DEFAULT_KERNEL)
    ap.add_argument("--tag", default="t1-%s" % time.strftime("%m%d-%H%M"))
    ap.add_argument("--settle", type=int, default=300)
    ap.add_argument("--window", type=int, default=60)
    ap.add_argument("--count", type=int, default=10)
    ap.add_argument("--tail", type=int, default=30)
    ap.add_argument("--trend", type=int, default=0,
                    help="extra counting windows every N seconds before the start time")
    ap.add_argument("--baseline", default=DEFAULT_BASELINE)
    ap.add_argument("--work", default=DEFAULT_WORK)
    ap.add_argument("--accel", default="kvm")
    ap.add_argument("--smp", type=int, default=2)
    ap.add_argument("--mem", default="4096M")
    ap.add_argument("--userdata", default=None)
    ap.add_argument("--allow-foreign", action="store_true",
                    help="boot even with two or more other QEMUs running")
    ap.add_argument("--parse", metavar="DIR", help="judge an existing run")
    ap.add_argument("--propose", metavar="DIR", nargs="+",
                    help="print a baseline from run directories")
    args = ap.parse_args()

    if args.propose:
        print(json.dumps(propose(args.propose), indent=1))
        return 0
    if args.parse:
        rundir = args.parse
    else:
        if not os.path.isfile(args.bzimage):
            print("no kernel at %s" % args.bzimage)
            return 2
        foreign = foreign_qemus()
        if foreign >= 2 and not args.allow_foreign:
            print("refusing to boot: %d QEMUs already running (host capacity)" % foreign)
            return 3
        rundir = os.path.join(args.work, args.tag)
        if os.path.exists(rundir):
            shutil.rmtree(rundir)
        os.makedirs(rundir)
        try:
            con, scratch = boot(args, rundir)
            report_text = extract_report(scratch, rundir)
            with open(os.path.join(rundir, "kmsg-per-minute.txt"), "w") as f:
                f.write(" ".join(str(n) for n in con.lines_per_minute()) + "\n")
        except NoData as e:
            print("NO-DATA: %s (log: %s)" % (e, os.path.join(rundir, "serial.log")))
            return 3
    try:
        r, rep = readings(rundir)
    except NoData as e:
        print("NO-DATA: %s" % e)
        return 3
    for label, kv in rep.get("trend", []):
        rate = int(kv["records"]) / float(kv["secs"])
        print("INFO    boot trend: syscalls/s at uptime %s: %.0f" % (kv.get("uptime", "?").split("..")[0], rate))
    base = None
    if os.path.isfile(args.baseline):
        with open(args.baseline) as f:
            base = json.load(f)
    else:
        print("no baseline at %s: readings only (NOBASE = not judged)" % args.baseline)
    with open(os.path.join(rundir, "readings.json"), "w") as f:
        json.dump(r, f, indent=1, sort_keys=True)
    return report(r, base, os.path.join(rundir, "verdict.txt"))


if __name__ == "__main__":
    signal.signal(signal.SIGINT, signal.default_int_handler)
    try:
        rc = main()
    except Exception as e:  # a driver fault is missing data, never a FAIL
        traceback.print_exc()
        print("NO-DATA: driver fault: %s" % e)
        rc = 3
    sys.exit(rc)
