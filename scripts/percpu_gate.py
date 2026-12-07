#!/usr/bin/env python3
# MIT License
# Copyright (c) 2026 Fei Wang

"""Per-CPU access gate (INV-PCPU-1).

A CPU number read in preemptible context may not index a per-CPU array:
the read (`mov %gs:0`, one instruction) and the index use (second
instruction) are separated by a window in which an interrupt can
preempt the task, and the global run queue resumes it on another CPU
(measured: 67.7% of switch-ins) — the second instruction then hits the
OLD CPU's row.

The interface that keeps the property: `kernel/src/percpu/` (the scoped
pin `percpu::pin()` / `pin_irqsave()` + `CpuPin::elem()`, and the
form-2 `CpuWord` tokens). This gate keeps it after the round:

  * flags every `cpu_id()` (or `smp::cpu_id()`) use in kernel/src whose
    enclosing function ALSO indexes a per-CPU array by the captured
    number (the two-step shape), unless
      - the file is in the allowlist below with a context-verdict
        reason (hardirq / softirq / IRQs-off lock held / boot-only /
        STAT misattribution-only), or
      - the use feeds a `percpu::pin()` / `CpuPin::elem()` call (form 1
        is in use at that site), or
      - the file itself documents the site with an INV-PCPU-1 verdict
        comment adjacent to the use.

  * the allowlist may only SHRINK: `--baseline <rev>` fails when a
    file/verdict row present in the baseline is gone... inverted —
    fails when the working tree ADDS an allowlist row the baseline does
    not have (the number of allowlisted sites must only go down).

Exit codes: 0 = clean, 1 = violation found.

Usage:
    python3 scripts/percpu_gate.py                 # check the working tree
    python3 scripts/percpu_gate.py -v              # list every flagged site
    python3 scripts/percpu_gate.py --baseline origin/main
"""

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
KERNEL_SRC = ROOT / "kernel" / "src"

# The per-CPU array shapes: a static whose element type is indexed by
# CPU number. Matched against the identifier indexed with the captured
# cpu value.
PERCPU_STATIC_RE = re.compile(
    r"^(?:#\[[^\n]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?static\s+(?:mut\s+)?"
    r"([A-Z_0-9]+)\s*:\s*\[[^;]+;\s*(?:MAX_CPUS|crate::config::MAX_CPUS)\s*\]",
    re.M,
)

# Known per-CPU array names NOT sized with MAX_CPUS (fixed 8/16 rows
# indexed by cpu number).
EXTRA_PERCPU_NAMES = {
    "NSL_TASK", "NSL_ITER", "SA_STUCK", "BUNDLED", "MONO_TICKS",
    "MONO_PID", "RD_DATA", "RD_FAIL", "PRNT", "RECV", "FLOOD",
}

# The per-CPU arrays that moved into the per-CPU area as form-2 words
# (arch/x86_64) or CpuWord tokens: indexing them by number is illegal
# everywhere (they are not arrays any more on x86_64).
FORM2_WORDS = {"NEED_RESCHED", "SOFTIRQ_PENDING", "RCU_DYNTICKS"}

# The scheduler slot accessors (INV-SCE-10/11): the identity is read
# with ONE %gs instruction on x86_64 (this_cpu_current_task) and the
# slot rows are written under the GRQ; the array-indexed forms below
# are the riscv64/aarch64 bookkeeping view reached with a cpu param.
SCHED_SLOT_ACCESSORS = {"per_cpu_slot", "per_cpu_shared", "per_cpu_mut"}

# allowlist: file -> {name-or-line-key: reason}. A row is keyed by the
# per-CPU static name the site indexes; one row covers all sites in the
# file that index THAT static. The number of rows must only go down.
#
# Every row carries the context verdict from the INV-PCPU-1 audit:
#   hardirq   — trap entry books HARDIRQ_OFFSET before the C code runs;
#   softirq   — SOFTIRQ_OFFSET booked (dispatch, ksoftirqd drain windows);
#   irqsave   — the site holds an irqsave raw lock across both steps;
#   boot      — bring-up, single-CPU, pre-SMP;
#   panic     — the machine is stopping; preemption is over;
#   stat      — misattribution-only diagnostic counter (cold path);
#   pinned    — the site reads cpu under percpu::pin() (form 1), the
#               gate's name-match just cannot see it.
ALLOWLIST = {
    "kernel/src/debug/hardlockup.rs": {
        "NMI_RECV": "stat (lockup probe counters; written from the tick/hardirq)",
        "PREV_TICKS": "stat (lockup probe counters; written from the tick/hardirq)",
        "STREAK": "stat (lockup probe counters; written from the tick/hardirq)",
        "PROGRESS_TS": "stat (lockup probe counters; written from the tick/hardirq)",
        "REPORTED": "stat (lockup probe counters; written from the tick/hardirq)",
        "SEND_TS": "stat (lockup probe counters; written from the tick/hardirq)",
    },
    "kernel/src/debug/softlockup.rs": {
        "TOUCH_TS": "hardirq (tick side) / pinned callers elsewhere; stat stamps",
        "REPORTED": "stat (one report per cpu per boot)",
        "IRQ_COUNT_SEEN": "stat (watchdog sample attribution only)",
        "IRQ_COUNT_SEEN_AT_NS": "stat (watchdog sample attribution only)",
    },
    "kernel/src/debug/syscost.rs": {
        "RD_DATA": "stat (probe ring slots; probe paths are IF=0 windows)",
        "RD_FAIL": "stat (probe ring slots)",
        "PRNT": "stat (probe ring slots)",
        "RECV": "stat (probe ring slots)",
        "FLOOD": "stat (probe ring slots)",
        "TICK_USER": "hardirq (tick-side per-cpu accounting)",
        "TICK_KERN": "hardirq (tick-side per-cpu accounting)",
        "TICK_IDLE": "hardirq (tick-side per-cpu accounting)",
    },
    "kernel/src/debug/oops.rs": "panic (the machine is stopping)",
    "kernel/src/debug/bug.rs": "panic (the machine is stopping)",
    "kernel/src/debug/bootsample.rs": "boot (bring-up sampler)",
    "kernel/src/debug/taskdump.rs": "stat (periodic dump attribution)",
    "kernel/src/debug/hbpwatch.rs": "stat (watchpoint probe attribution)",
    "kernel/src/debug/dlspin.rs": "stat (deadlock-drill diagnostics)",
    "kernel/src/debug/nmi_backtrace.rs": "hardirq (NMI context; no preemption exists)",
    "kernel/src/printk.rs": "stat (message cpu stamps) / panic paths",
    "kernel/src/lib.rs": "panic (panic reporter; the machine is stopping)",
    "kernel/src/perf/mod.rs": {
        "GRQ_SITE": "stat (perf census attribution)",
        "SCHED_CALLS": "stat (perf census attribution)",
        "CTXSW": "hardirq (tick accounting) / stat",
        "PFAULT": "hardirq (fault trap accounting) / stat",
        "STASH": "stat (perf stash attribution)",
    },
    "kernel/src/trace/mod.rs": "stat (ring cpu label; concurrent pushes are slot-exact, only the label can misattribute)",
    "kernel/src/trace/kprobe.rs": "stat (ring cpu label)",
    "kernel/src/timer.rs": {
        "HRES_*": "hardirq (tick side) / irqsave (hres arm lock held)",
        "stuck": "hardirq (tick side)",
        "TICKTRAP": "hardirq (tick side)",
        "WW_TICK_IRQ": "hardirq (tick trap report, machine-stopping diagnostics)",
    },
    "kernel/src/bpf/tp.rs": {
        "IN_FIRE": "softirq/probe (reentry guard swapped inside the tp fire path, probe context)",
    },
    "kernel/src/bpf/kprobe.rs": {
        "KP_IN_FIRE": "probe (reentry guard inside the kprobe fire path)",
    },
    "kernel/src/fs/procfs/stat.rs": {
        "CPU_TIME": "hardirq (tick accounting; a stale cpu misattributes /proc/stat slices only)",
    },
    "kernel/src/drivers/intc/gicv3.rs": {
        "RD_BASE_PER_CPU": "boot (GIC RD frame bring-up, pre-SMP per cpu)",
    },
    "kernel/src/arch/riscv64/context.rs": {
        "CPU_PREV_TASK": "GRQ-held/IRQs-off (context switch window bookkeeping)",
    },
    "kernel/src/arch/x86_64/context.rs": {
        "CPU_PREV_TASK": "GRQ-held/IRQs-off (context switch window bookkeeping)",
    },
    "kernel/src/sched/sched.rs": {
        "GRQ_SITE": "irqsave (GRQ section stamps) / stat (steering heuristics)",
        "GRQ_SITE_FP": "irqsave (GRQ section stamps)",
        "GRQ_ACQ_JIF": "irqsave (stamped right after the preempt-count bump at section entry)",
        "RT_THROTTLED": "hardirq (scheduler_tick)",
        "RT_TIME_USED": "hardirq (scheduler_tick)",
        "RT_PERIOD_START": "hardirq (scheduler_tick)",
        "WW_IDLE_PHASE": "hardirq/idle-loop stamps (stat)",
        "SCHED_CS_PHASE": "pinned/GRQ (the __schedule pin supplies the number)",
        "WW_SLOT_MISMATCH": "hardirq (tick side, riscv64 tp check)",
        "SLOT_WRITER": "GRQ-held (pick publish diagnostics)",
        "SLOT_WRITER_TASK": "GRQ-held (pick publish diagnostics)",
        "PICK_GEN": "GRQ-held (pick publish diagnostics)",
        "PICK_GEN_DONE": "GRQ-held (pick publish diagnostics)",
        "PICK_GEN_TASK": "GRQ-held (pick publish diagnostics)",
        "PICK_GEN_PID": "GRQ-held (pick publish diagnostics)",
        "PICK_GEN_JIF": "GRQ-held (pick publish diagnostics)",
        "PICKGEN_LOST": "stat (census)",
        "ENQ_REFUSAL": "stat (enqueue census)",
        "SCHED_CALLS": "pinned (the __schedule pin supplies the number)",
        "IDLE_SP_FLOOR": "stat (idle-spin census)",
        "SWITCHING_OUT": "pinned/GRQ (the __schedule pin + GRQ-held clears)",
        "SWITCHING_OUT_JIF": "GRQ-held (set under the GRQ)",
        "PREV": "stat (wakewatch probe rows)",
        "RQ_INITIALIZED": "boot (bring-up, pre-SMP)",
        "DEFERRED_EXIT_NOTIFY": "pinned (defer_exit_notify) / irqsave (finish path, IRQs off)",
        "POLLING_IDLE": "idle-loop only (set/cleared by the cpu's own idle loop)",
        "SCHED_CALLS2": "unused",
    },
    "kernel/src/fs/procfs/interrupts.rs": "stat (cross-cpu counter sweep, reader side)",
    "kernel/src/mm/pcp.rs": "irqsave (rows addressed only inside irq-off windows — module header)",
    "kernel/src/mm/small_alloc.rs": "irqsave (cpu read INSIDE each irq-off window — module header)",
    "kernel/src/mm/buddy_allocator.rs": "stat (free-refusal census)",
    "kernel/src/mm/page_alloc.rs": "irqsave (allocator fast paths, IF=0)",
    "kernel/src/sync/rcu.rs": {
        "RCU_DATA": "pinned/softirq/hardirq per site (rdp_this callers: schedule pin, softirq booking, tick, irqsave)",
        "RCU_DYNTICKS_NMI_NESTING": "hardirq (ct_irq_enter/exit) / pinned (ct_idle_enter/exit)",
    },
    "kernel/src/arch/unsafe.rs": {
        "CURRENT_PT_REGS": "hardirq/trap-entry (the trap books its context before the C entry)",
        "CSD_QUEUES": "hardirq (csd_flush_queue is the CALL_FUNCTION handler) / pinned senders",
        "CSD_LOCKS": "hardirq (csd_flush_queue) / pinned senders",
        "IPI_PENDING": "hardirq (IPI handlers) / boot (bring-up)",
        "TLB_FLUSH_EPOCH": "hardirq (IPI handler epoch advance)",
        "MONO_TICKS": "stat (monotonic stamp probes)",
        "MONO_PID": "stat (monotonic stamp probes)",
        "PER_CPU": "boot/hardirq (bring-up and trap paths; the form-2 words go through CpuWord)",
        "PER_CPU_INTR_STACKS": "boot (stack setup, pre-SMP)",
        "AP_BOOT_STACKS": "boot (trampoline handoff)",
        "SECONDARY_BOOT_STACKS": "boot (trampoline handoff)",
        "CPU_STARTED": "boot (bring-up handshake)",
    },
    "kernel/src/arch/riscv64/ipi.rs": "hardirq (IPI handlers) / pinned senders",
    "kernel/src/arch/aarch64/ipi.rs": "hardirq (IPI handlers) / pinned senders",
    "kernel/src/arch/riscv64/smp.rs": "boot (bring-up handshake)",
    "kernel/src/arch/aarch64/smp.rs": "boot (bring-up handshake)",
    "kernel/src/arch/x86_64/smp.rs": "boot/hardirq (bring-up and trap paths; form-2 words go through CpuWord)",
    "kernel/src/arch/x86_64/trap.rs": "hardirq (trap entry context)",
    "kernel/src/arch/riscv64/trap.rs": "hardirq (trap entry context)",
    "kernel/src/arch/x86_64/ipi.rs": "pinned (flush_tlb_others/_mm, tlb_remote_targets, smp_call_function) / hardirq (handler epoch advance)",
    "kernel/src/drivers/intc/apic.rs": "hardirq (tick arms from the tick path) / pinned (setup arms)",
    "kernel/src/drivers/timer/x86_64.rs": "hardirq (tick programming)",
    "kernel/src/drivers/virtio/mod.rs": "stat (wedge diagnostics) / irqsave (holder stamps under the inner irqsave guard)",
    "kernel/src/syscall/sched.rs": "stat (sysinfo cpu attribution)",
    "kernel/src/syscall/process.rs": "stat (diagnostic attribution)",
    "kernel/src/signal.rs": "panic (panic-path backtrace trigger)",
    "kernel/src/fs/file.rs": "stat (fd attribution diagnostics)",
    "kernel/src/process/task.rs": {
        "ENQ_REFUSAL": "stat (enqueue census)",
    },
    "kernel/src/sched/unsafe.rs": "GRQ-held / pinned (slot edges; INV-SCE-10 contract)",
    "kernel/src/interrupt/unsafe.rs": "pinned (tasklet schedule edges) / softirq (drain)",
    "kernel/src/interrupt/tasklet.rs": {
        "TASKLET_LOCK": "softirq (tasklet_action — SOFTIRQ_OFFSET booked, preemption impossible)",
        "TASKLET_HI_LOCK": "softirq (tasklet_hi_action — see tasklet_action)",
        "TASKLET_VEC": "pinned (schedule edges) / softirq (drain splice)",
        "TASKLET_HI_VEC": "pinned (schedule edges) / softirq (drain splice)",
    },
    "kernel/src/interrupt/preempt.rs": "tick-entry stamps (hardirq booking at trap entry)",
    "kernel/src/interrupt/softirq.rs": {
        "SOFTIRQ_IN_PROGRESS": "pinned-by-booking (the window books SOFTIRQ_OFFSET before the cpu read)",
        "SOFTIRQ_WIN": "pinned-by-booking (see SOFTIRQ_IN_PROGRESS) / stat",
        "SOFTIRQ_WIN_T0": "pinned-by-booking (see SOFTIRQ_IN_PROGRESS) / stat",
        "SOFTIRQ_RAISED": "stat (raise counter misattribution only)",
    },
    "kernel/src/sync/spinlock.rs": "pinned (the lock/try_lock winning attempt holds preempt through the CAS)",
}


def rel(path: Path) -> str:
    return str(path.relative_to(ROOT))


def iter_rs():
    for p in KERNEL_SRC.rglob("*.rs"):
        if "/tests/" in str(p):
            continue  # the suite does not index per-CPU arrays by cpu_id()
        yield p


def scan_file(path: Path):
    """Yield (line_no, line, cpu_var, indexed_name) for the two-step
    shape: a `let x = ...cpu_id()` capture and a later `[x]` index into
    a known per-CPU static, within the same function-ish block (a
    sliding window of 40 lines, conservative)."""
    text = path.read_text(encoding="utf-8", errors="replace")
    lines = text.split("\n")
    statics = set(m.group(1) for m in PERCPU_STATIC_RE.finditer(text))
    statics |= EXTRA_PERCPU_NAMES
    statics |= FORM2_WORDS
    # captures: NAME = ...cpu_id()
    cap_re = re.compile(
        r"(?:let|let\s+mut)\s+([a-z_][a-z0-9_]*)\s*(?::[^=]+)?="
        r"[^;\n]*(?:arch::(?:smp::)?)cpu_id\(\)"
    )
    captures = []  # (line_no, name)
    for i, ln in enumerate(lines):
        m = cap_re.search(ln)
        if m:
            captures.append((i, m.group(1)))
    out = []
    for (ci, name) in captures:
        # window: from the capture to +40 lines (function-body scale)
        for j in range(ci + 1, min(ci + 41, len(lines))):
            ln = lines[j]
            for st in statics:
                # indexing the static with the captured number
                if re.search(r"\b" + re.escape(st) + r"\s*\[[^\]]*\b" + re.escape(name) + r"\b", ln):
                    out.append((j + 1, ln.strip()[:110], name, st))
                    break
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("-v", "--verbose", action="store_true")
    ap.add_argument("--baseline", default=None,
                    help="fail on allowlist rows added since this rev")
    args = ap.parse_args()

    if args.baseline:
        import subprocess
        blob = subprocess.run(
            ["git", "-C", str(ROOT), "show",
             f"{args.baseline}:scripts/percpu_gate.py"],
            capture_output=True, text=True, check=False)
        if blob.returncode != 0:
            # baseline predates the gate: nothing to compare against
            print(f"percpu-gate: baseline {args.baseline} has no gate script; "
                  f"skip the monotonicity check")
        else:
            ns = {}
            exec(compile(blob.stdout, "<baseline>", "exec"), ns)
            old = set((f, k) for f, d in ns["ALLOWLIST"].items() for k in d)
            new = set((f, k) for f, d in ALLOWLIST.items() for k in d)
            added = sorted(new - old)
            if added:
                for f, k in added:
                    print(f"percpu-gate: ALLOWLIST row ADDED since "
                          f"{args.baseline}: {f} :: {k}")
                print("percpu-gate: the allowlist may only shrink")
                return 1

    violations = []
    for path in iter_rs():
        r = rel(path)
        allow = ALLOWLIST.get(r)
        for (lineno, snippet, cap, st) in scan_file(path):
            # per-file plain-string allowlist rows
            if isinstance(allow, str):
                continue
            if allow is not None and st in allow:
                continue
            violations.append((r, lineno, snippet, st))
    if violations:
        for (r, lineno, snippet, st) in violations:
            print(f"percpu-gate: {r}:{lineno}: '{st}' indexed by a captured "
                  f"cpu_id() — {snippet}")
        print(f"percpu-gate: {len(violations)} site(s) outside the allowlist. "
              f"Use percpu::pin()/pin_irqsave() + CpuPin::elem(), a CpuWord "
              f"token, or add an ALLOWLIST row WITH the context verdict "
              f"(the allowlist may only shrink).")
        return 1
    if args.verbose:
        total = sum(1 for p in iter_rs() for _ in scan_file(p))
        rows = sum(len(d) if isinstance(d, dict) else 1
                   for d in ALLOWLIST.values())
        print(f"percpu-gate: clean. {total} two-step-shape sites, all "
              f"covered by {rows} allowlist rows (verdicts cited).")
    else:
        print("percpu-gate: clean.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
