# Rux Kernel Project - AI Assistant Guide

This document provides project context and development guidelines for AI assistants.

## ⚠️ Core Principle (Absolutely Must Not Be Violated)

### **Full POSIX/ABI Compatibility**

This is the **highest guiding principle** for Rux kernel development. All design and implementation decisions must adhere to this principle.

**Core Requirements**:
- **100% POSIX Compatible**: Full compliance with POSIX standards
- **Linux ABI Fully Compatible**: Binary compatible with Linux kernel ABI
- **System Call Compatible**: Use Linux system call numbers
- **Filesystem Compatible**: Support Linux filesystems (ext4, btrfs)
- **ELF Format Compatible**: Executable format identical to Linux

**Design Philosophy**:
- **External interfaces must be 100% compatible** with the target ABI
- **Advantageous internal design divergences are kept, not apologized for**:
  where Rux's internal design differs from the mainstream approach and
  holds an advantage, keep our design as long as (1) external compatibility
  is intact, (2) LTP passes the affected families, (3) no upper-layer
  software breaks. Record every such divergence in
  `docs/architecture/design-divergences.md` (template inside; first entry:
  the global run queue).

**Reference Resources**:
- Linux man pages (`man 2 syscall`) - for interface specifications
- POSIX standard: https://pubs.opengroup.org/onlinepubs/9699919799/ - for API behaviors
- Linux kernel source: https://elixir.bootlin.com/linux/latest/source - for understanding interface behaviors only

> **Key**: Our goal is to build a Linux-compatible OS kernel in Rust. External interfaces must be identical to Linux. Internal implementation is completely free - use the best design possible.

---

## ⚠️ Communication Style (user requirement)

When reporting to the user, **write like a normal engineer talking to a
colleague**:

- Plain language. No dramatic metaphors or marketing tone ("fleet",
  "full complement", "ignition", "salvage", "caught the culprit",
  "final hurdle" — all banned).
- State facts directly: what was fixed, what the root cause was, how it
  was verified, what is still broken.
- Call background tasks "background tasks" or by their plain name — no
  codenames the user then has to cross-reference.
- Reports need concrete numbers and conclusions ("LTP passes went from
  801 to 850"), not vague adjectives ("historic breakthrough",
  "major victory").
- The repository is English-only: commit messages, comments, docs, and
  code all in English (Chinese is fine in conversation with the user).

---

## Merge Gate (binding for ALL kernel-code changes — user policy 2026-10-25)

Every merge into `main` is reviewed on **two dimensions: functional correctness AND performance**. A change that is functionally correct but regresses performance does not merge until fixed or justified with numbers.

The gate, in order (coordinator runs it; lanes pre-verify to avoid surprises):

1. **Dual-arch build** (`PLATFORM=x86_64 make build`, then `rm build/.config && make build`) — rc=0 both.
2. **riscv64 regression boot** (minimal rootfs scripted serial: cd/proc, rc=0, zero panics).
3. **`make test`** on riscv64 — full suite green (3587 of 3587 on 2026-12-22).
4. **Performance gate** — measured with stock tools on the DEFAULT RELEASE kernel (procfs / tracefs + guest probes `pbench`, `t1probe`; user mandate 2026-12-09: no instrumented kernel builds for measurement), against the last-accepted baseline in `docs/development/perf-gate-baseline.md` and `docs/development/perf-gate-tier1.json`. **General principle (user mandate 2026-10-25): ANY subsystem that can affect system performance gets gate-code guardianship — if it is not measured, add the tool that measures it (a stock-interface tool — the 2026-12-09 mandate replaced "add a kernel DFX counter" with "measure from outside the kernel").** The named guarded domains so far (a change touching any of them needs its domain check explicitly reported, not just the generic tiers; the syscost-instrument rows below were retired with that instrument on 2026-12-09 — their successors are the Tier-1 probe bands and pbench):
   - **Guarded domain: memory allocation/reclaim** (mm/, small_alloc, buddy, page cache) — no reclaim-slowpath emergence on standard boots (Tier-1 reclaim row ≤ 0), zone free floor unchanged on standard loads (Tier-1 MemFree row), pbench alloc-family rows within band.
   - **Guarded domain: scheduling** (sched/, timer/, wakeup paths) — census in band (TERM 8±2 / REFUSED 0±1 under the 2026-12-09 re-anchor), tick rate ≥ 99.5/s while busy (Tier-1 probe rows), context-switch rate and wake→pick deltas (pbench P2) within band.
   - **Guarded domain: filesystem hot paths** (fs/, ext4, bio, page cache) — pbench fs rows within band of baseline (stat/mkdir+rmdir/unlink/write+fsync medians), buffer-cache hit rate ≥ baseline.
   - **Tier 1 (all kernel changes)** — one quiet OH boot of the RELEASE kernel via `scripts/perf-gate.sh --tiers 1` (`scripts/test/tier1_boot.py`: q35, KVM, smp2, 4G, settle 300 s, 60 s window, ~7 min): the 26-band table in `docs/development/perf-gate-tier1.json` — boot clean (1 banner, 0 panic/OOM/init-exit), census TERM 8±2 / REFUSED 0±1, tick ≥ 99.5/s busy on every CPU, syscall rate / idle share / irq+softirq rates / pgfault+pgalloc rates / free memory in band, per-op in-kernel durations (tracefs sys_enter/sys_exit pairing, trimmed mean: null 67 ns / clock_gettime 87 ns / read 385 ns / write 70 ns / nanosleep-1ms p99 1.1 ms) in band.
   - **Guarded domain: interrupts / IRQ paths** (arch trap, apic, softirq dispatch) — Tier-1 timer/softirq rate rows in band, no new IRQ-OFF print classes (Tier-1 kernel-line summary), tick delivery ≥ 99.5/s.
   - **Guarded domain: IPC** (unix sockets, pipes, sysv ipc) — pbench P5 pipe/unix roundtrip medians within band, connect-storm volumes within band.
   - **Guarded domain: binder** (ipc/binder.rs) — SLOW-TXN classes stable (queue=0 ms on clean boots; no new cost class outside the known image-side 15/30/89 s family), transaction throughput not regressed on standard loads (Tier-1 kernel-line SLOW-TXN summary + pbench).
   - **Tier 2 (changes touching hot paths: mm/, sched/, fs/, ipc/, binder/, timer/, arch trap)** — additionally one `pbench` boot: P1-P7 medians within ±20% of the baseline column or improved.
   - **Tier 3 (allocator or IRQ-path changes)** — the IF=0 probe went away with the syscost instrument; Tier 3 reports SKIP on a release kernel until a stock-interface successor lands. Such changes gate on Tier 1 + Tier 2 plus a written justification.
   - Baseline updates only via a merge that passed its own tier; regressions block the merge until fixed or justified in writing with numbers.

---

### Platform priority (user directive 2026-10-31): x86_64-FIRST

The host is x86 with KVM — the fastest virtualization for x86 guests
(near-native; our own A/B: reference kernel p1_null 0.040µs KVM vs
0.240µs TCG, 6x; IO/timer paths larger). Consequences:
- The PRIMARY dev/test/perf loop is x86_64 + KVM (`-accel kvm`): fast
  iteration, perf numbers closest to real hardware. Perf work is
  measured on x86/KVM first.
- ALL functional, performance, LTP and compatibility testing runs on
  x86_64 + KVM (user directive 2026-10-31): the OH campaign already
  boots KVM (oh-boot.sh ACCEL=kvm default, lb-boot.py -accel kvm); LTP
  scans, pbench batteries, suite runs and compatibility checks all
  target x86_64+KVM first. riscv64/aarch64 remain triple-arch BUILD +
  suite regression gates (TCG boots — KVM cannot emulate them on an
  x86 host) but carry no performance or compatibility testing duty
  until x86 is stable and optimized.
- ~90% of the kernel is arch-generic (fs/mm/ipc/sched/syscall):
  optimizations landed via x86/KVM measurement carry to every arch;
  only arch-specific hot paths (entry/exit, TLB, context switch) are
  x86-priority for now.
- Fair-comparison rule stays: when comparing two kernels, same accel
  both sides (the perf-syscall calibration lesson).

## Current Goals (2026-12)

Two active goals, in priority order:

1. **Stability of the OpenHarmony x86_64 image.** The minimum that
   counts as stable is the user directive of 2026-12-24: stress tests
   and monkey tests running in OpenHarmony for at least 72 hours with
   no panic. A boot that reaches the lock screen is where that run
   starts; the earlier wording of this item ("every boot reaches the
   lock screen, with no panic, and the slow boots are explained") is
   the floor under the bar, not the goal. The half-hourly patrol
   works from
   `/home/william/rux-agents/irqstack/run/oh-stability-state.md`
   (rules, state, task list). Boot state on 2026-12-19: 48 boots, 43 at
   the lock screen (38 of them at 10.1 s, the fast ones at 8.0 s),
   about 5 in 48 stayed at the logo or the animation; where the 6 s
   of a slow boot go (hilogd 0.47 s against 1.00 s, SystemUI
   `onCreate` 2.53 s against 9.1 s) is not known yet.
2. **Maximize the LTP pass rate** on the 1,795-test list
   (`/home/william/rux-agents/ltp-fixes/run/tests-r22.txt`). The last
   accepted full scan on main (2026-12-19): 1144 PASS, 163 FAIL,
   26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 5 WARN, 2 POISON, 449 TCONF. A
   full scan is `scripts/test/ltpscan/scan-x86_64.py` on x86_64 with
   KVM; the scans of the merge gates are kept as
   `/home/william/rux-agents/irqstack/run/ltp-full-<tag>.txt`.

The rest of this file describes how to work toward those goals without
stepping on concurrent agents.

## Project Overview

**Rux** is a Linux-like operating system kernel entirely written in Rust.

- **Language**: Rust (no_std, except for necessary platform assembly)
- **Architecture**: **x86_64 (q35, primary) + riscv64 (`virt`) + aarch64 (QEMU `virt`)**: one tree, 85% of it architecture-independent. x86_64 boots the Ubuntu 24.04 desktop image and the OpenHarmony image; Ubuntu 22.04 runs GNOME Shell on x86_64 and riscv64; aarch64 boots to an interactive root shell and runs the in-kernel suite (`make build PLATFORM=aarch64`, boot needs `-M virt,gic-version=3` — see docs/architecture/aarch64.md before touching that port)
- **Platform**: x86_64 on QEMU q35 with KVM (the primary loop); riscv64 and aarch64 on QEMU `virt` with TCG, MTTCG (`thread=multi`)
- **Userspace**: the Ubuntu 24.04 x86_64 image and the OpenHarmony x86_64 image (in `/home/william/rux-images/`), an Ubuntu 22.04 riscv64 rootfs (glibc), plus a musl-based minimal rootfs from `make rootfs`
- **Detailed status**: `docs/progress/roadmap.md` (kept up to date per milestone)

## Common Development Tasks

```bash
make build           # kernel only (default riscv64; PLATFORM=x86_64 or aarch64)
make user            # userspace for the minimal rootfs
make rootfs          # minimal (musl) rootfs image
make run             # boot minimal rootfs shell
make ubuntu-run      # build the x86_64 kernel, boot the Ubuntu 24.04 desktop (KVM)
make ubuntu-image    # rebuild the Ubuntu desktop test image
make oh-run          # build the x86_64 kernel, boot the OpenHarmony image (KVM)
make test            # in-kernel unit tests (PLATFORM=x86_64, riscv64 or aarch64)
```

- riscv64 default QEMU: `-M virt -accel tcg,thread=$(THREAD) -cpu rv64 -m 2G -smp 4`.
  `THREAD=single` restores single-threaded TCG for deterministic debugging.
  x86_64 boots use q35 with KVM.
- Never hand-write the qemu command for the standard flows; the Makefile
  carries required parameters. For custom runs, copy from an existing
  driver (e.g. `rux-agents/soak-24h/soak.py`).

## Key Files

- **Kernel.toml** - main kernel configuration (compiled into `kernel/src/config.rs` by build.rs; do not edit the generated file)
- **kernel/src/arch/riscv64/trap.rs**, **kernel/src/arch/x86_64/trap.rs** - trap/panic printer (KERNPANIC report + kernel-stack dump)
- **kernel/src/drivers/virtio/** - virtio-blk PCI/MMIO, async completions, descriptor windows (see `docs/architecture/lock-ordering.md` before touching lock nesting here)
- **kernel/src/fs/ext4/**, **kernel/src/fs/bio.rs** - filesystem + block layer (batch async reads, page cache)
- **test/** - guest probes, restored from `userspace/probes/probes.tar.gz` (x86_64 builds use the musl toolchain of `toolchain/`)
- **/home/william/rux-images/** - all disk images, outside the repository (`ubuntu/ub2404.img`, `oh/`); always boot with `-snapshot` + `file.locking=off`

## Parallel-Agent Workflow (how this repo is actually developed)

Work happens in per-task worktrees under `/home/william/rux-agents/<name>/`
(53 on 2026-12-22). Each background agent:

1. Creates/uses its own worktree, builds its own kernel there.
2. Commits fixes on a branch with **English commit messages**.
3. The main session reviews, cherry-picks into `main`, builds, smoke-boots,
   and pushes — only after the smoke boot reaches the login screen.
4. Merges that touch the same files (e.g. the virtio completion path, which
   has been reworked more than once) need semantic reconciliation, not
   mechanical conflict resolution.

**Concurrency: at most 5 background agents at a time (user directive
2026-11-23: five at a time, the rest wait; 5 is a cap, not a target);
auto-resume after quota exhaustion.** API quota limits kill all agents
mid-work a few times a day. That is expected and handled: worktrees
persist, so on session resume the main thread must automatically
(1) inventory every worktree for uncommitted changes and unmerged
branches, (2) cherry-pick/merge finished work into main (build +
smoke-boot before push), (3) clean up QEMU processes whose owning agent
is gone (map PID cmdline → worktree; never kill live agents'
instances; `pkill` stays forbidden), and (4) relaunch the queue up to
that cap without waiting for instructions. The user only ever says
"继续".

**Safety-and-performance ledger (user directive 2026-11-03):
docs/architecture/safety-and-performance.md is the continuously-grown
answer to "did they trade safety for speed" — every merged round that
lands a safety property, a performance number, or a bug-class
elimination appends its evidence there in the same change. The bug
taxonomy (§2) tracks that every memory-corruption-class bug lived in
audited unsafe and none in safe code; honest gaps go to §5, closures
move them up. Artifact pointers and same-rig A/B numbers only.**

**Design-register rule (user directive 2026-11-03): every landed
architectural advantage — performance, safety, correctness,
observability — is recorded in docs/architecture/rust-native-register.md
WITH measured evidence in the same change (numbers, same-rig A/B). The
register's purpose: a reader must see original Rust-native engineering,
not a C-to-Rust translation. Interface-level divergences additionally
carry D-numbers in docs/architecture/design-divergences.md. No numbers =
placeholder, not an entry.**

**Test-case archive (user rule 2026-11-02): guest test-case sources are
archived under `userspace/probes/` as a tarball + extraction script ONLY
(`userspace/probes/probes.tar.gz` + `extract.sh`) — never commit loose
guest source files under `test/`. Host-side boot drivers (.py/.sh)
stay in `scripts/test/` when they are shared, or in the lane worktree's
`run/`. New test cases get appended to the tarball; the extraction
script restores them to `test/` when needed.**

**Image store (user rule 2026-10-30): ALL disk images live in /home/william/rux-images/ (outside every repo/worktree, invisible to git) — oh/ (the OpenHarmony images: system, vendor, userdata, updater, ramdisk and the product images), aarch64/ (a64-rootfs.img + a64-userspace), ubuntu/ (ub2404.img and the earlier desktop test images), musl/ and testimages/ (the minimal rootfs builds). Worktrees reference them by SYMLINK only; boots use -snapshot + file.locking=off. Never place real image bytes inside a worktree (a disk cleanup once deleted a whole campaign's assets that way). Rebuildable scratch (probe disks) stays in the lane worktree's run/.

**Resource discipline (mandatory — the host runs many QEMUs at once):**

- Boot shared images with `-snapshot` and `file.locking=off` only.
- Each agent kills only QEMU PIDs it started; `pkill qemu` is forbidden.
- Default to `-smp 2 -m 1G` for test runs; SMP4/2G only for final validation.
- Long scans run detached (`setsid`) so tool timeouts don't kill them.
- Host memory is often near capacity: if QEMU fails to start, wait and
  retry instead of piling on.
- **The main-repo root stays clean (user rule, violated repeatedly): no
  scratch scripts, drivers, logs, or images there — not even gitignored
  ones. Boot drivers and temp scripts live in YOUR worktree's `run/`
  directory. If a script must be shared, it goes in `test/` or `run/`
  with a committed purpose.**

**Known-flaky vs real regressions:** when a full LTP scan shows new
failures, rerun those cases in isolation (2x) before treating them as
regressions — host load produces timeout/precision flakes (observed:
accept02, getrusage04, kill02, genfmod, rename/statfs families).
EIO results with no line in the kernel's log (mkdir, create, a flush
returning -5) are the host out of memory, not the kernel: the device
answers with an error when its image writes fail (2026-12-22: two
suite runs while 8.6 to 10.9 GB of swap were in use). Read `sar -r`
and `sar -S` for the time of the run before reading the kernel;
`make ci` refuses to start on such a host (its host phase).

## Debugging Aids

- **Observability policy (user directive 2026-11-02)**: NEW kernel
  observability goes through TRACEPOINTS in the unified trace-event
  framework (`kernel/src/trace/`, exposed via tracefs at
  /sys/kernel/tracing — reference semantics). The bespoke `dfx=` switch
  table (`kernel/src/dfx/switches.rs`) is FROZEN legacy: it keeps
  working for the lanes still hunting with it, but it must not grow —
  add a tracepoint in the reference's shape instead. The migration
  ledger mapping each bespoke instrument to its replacement lives in
  the dfx-trace lane's TASK.md.
- Serial console output is the primary log (`console=ttyS0`).
- `dfx=taskdump,watchdog` boot flags enable periodic task dumps and the
  spinlock/deadlock watchdog; `dfx=memwatch` adds heap/page accounting.
- On kernel panic the trap printer emits epc/ra/sp/badaddr plus 24 stack
  words — symbolize with `riscv64-linux-gnu-addr2line -e <kernel> <addr>`
  (riscv64) or `addr2line -e <elf> <addr>` (x86_64).
- `debugfs` on a copied disk image extracts guest-side logs without booting.
- ext4 read/write coherence, virtio completion ordering, and wake-path
  lifetimes are historically bug-dense: read the R-numbered comments in
  the code before changing them.

## 📚 Documentation

- **[Getting Started](docs/guides/getting-started.md)** - up and running
- **[Roadmap](docs/progress/roadmap.md)** - milestone status and history
- **Code standards**: docs/development/coding-standards.md (binding standards + per-section review checklist, grown from the bug history; append new bug classes there in the same change); docs/archive/2026-04-development-workflow.md (historical); the binding workflow is this file + [Test Reports](docs/test/README.md)
- **[Lock Ordering](docs/architecture/lock-ordering.md)** - in-kernel lock invariants (INV-LOCK-*)
- **[RISC-V Architecture](docs/architecture/riscv64.md)** / **[Boot](docs/architecture/boot.md)** / **[Memory](docs/architecture/memory.md)**
- **[Changelog](docs/progress/changelog.md)** / **[Quick Reference](docs/progress/quickref.md)**
