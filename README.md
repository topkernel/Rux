# Rux

<div align="center">

**A POSIX- and Linux-ABI-compatible operating-system kernel, written from scratch in Rust.**

Unmodified Ubuntu boots to a GNOME desktop. Unmodified Ubuntu 24.04 boots under systemd 255.
Unmodified OpenHarmony boots its full service mesh. No patches, no recompiles, no shims.

**450,000 lines of Rust · 3 architectures · 349 system calls · 1.16% `unsafe` · 2,601 in-kernel tests · LTP 1,139 / 1,869**

[![Rust](https://img.shields.io/badge/Rust-stable-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-riscv64%20%7C%20x86__64%20%7C%20aarch64-informational.svg)](#quickstart)
[![Tests](https://img.shields.io/badge/tests-LTP%201%2C139%20%C2%B7%20suite%202%2C601-brightgreen.svg)](#verification)
[![Code](https://img.shields.io/badge/code-449%2C818%20lines-blue.svg)](#what-450000-lines-hold)
[![unsafe](https://img.shields.io/badge/unsafe-1.16%25%20%C2%B7%2021%20audited%20files-orange.svg)](#safety-metered)
[![Divergences](https://img.shields.io/badge/design%20divergences-38-8A2BE2.svg)](https://topkernel.github.io/Rux/architecture/design.html#divergences)

Reports & documentation: **<https://topkernel.github.io/Rux/>** (中文 / EN)

</div>

---

## Design

Rux holds three properties at once. Each is an acceptance criterion, not a trade-off, and every claim below carries its number.

- **The ABI is the contract.** Everything userland can observe is fixed: syscall numbers and semantics, ELF loading, futex, the IPC interfaces, the on-disk filesystem format, the procfs, sysfs and tracefs layouts, down to the `uname` strings glibc's loader parses. Unmodified software is the acceptance test.
- **The internals are free.** No internal design is inherited from the mainstream's history. A departure is kept on evidence — compatibility intact, the affected LTP families green, no upper-layer software broken — and registered: **38 design divergences**.
- **Safety and speed are one design.** The checks a C kernel pays for at runtime are, here, mostly compile errors. The `unsafe` that remains is metered, fenced and audited, and every merge is measured against the reference kernel on the same rig.

## Compatibility is proved by boot

**349 system calls** on the asm-generic table, with x86_64's native numbering translated onto it. ELF loading with interpreter and auxv. futex with priority inheritance and robust lists. POSIX and SysV IPC, binder, keyrings. ext4 with jbd2. procfs, sysfs, debugfs, tracefs.

A curated syscall list proves little. Unmodified distribution images prove everything.

| Boots unmodified | What runs | How |
|---|---|---|
| **Ubuntu 22.04** | GNOME Shell desktop on x86_64 and riscv64 | the full boot chain passes a 2,100 s, 4-CPU, zero-panic gate |
| **Ubuntu 24.04** | systemd 255 to the multi-user and graphical targets | `make ubuntu-run` (x86_64) |
| **OpenHarmony** | 135+ services through to an interactive launcher — bootanimation, binder mesh, input pipeline — built by their original toolchains | `make oh-run` |

**LTP:** 1,139 of the 1,869-case compatibility list pass. Every remaining failure that belongs to the test or the image is adjudicated and recorded as such.

<p align="center">
  <img src="docs/images/ubuntu-gnome-shell-frame-2026-10-27.png" width="42%">&nbsp;
  <img src="docs/images/oh-launcher-2026-10-31.png" width="42%">
</p>
<p align="center"><sub>Unmodified Ubuntu 22.04 (GNOME Shell) and OpenHarmony (launcher) — one kernel underneath both.</sub></p>

<p align="center">
  <img src="docs/images/oh-boot-to-clock-2026-12-09.gif" width="720" alt="Terminal on the host: make oh-run builds the kernel, the VM starts, OpenHarmony boots to its lock screen, a swipe unlocks it, and the clock application opens from a tap on its icon">
</p>
<p align="center"><sub>`make oh-run` from the host to a running application, at 3x speed: the kernel is built from an empty build directory, the VM starts, OpenHarmony comes up to its lock screen, a swipe unlocks it, and a tap on the clock icon opens the application.</sub></p>

## What 450,000 lines hold

`kernel/` is 771 files and 449,818 lines, 438,070 of them Rust.

- **Scheduler.** One global run queue for every CPU (D-1): no per-CPU queues, no load balancer, no migration, ordered by five scheduling classes — stop, deadline (EDF with CBS), real-time FIFO/RR, fair, idle. Entities embed their rb-tree node, so the queue lock holds no allocation. 16 KiB kernel stacks behind a guard page, an adaptive tick, hrtimers, a typed timer wheel, a CPU cgroup. *Measured:* context switch 1.23–1.28 µs, queue pick 89–98 ns, lock hold 241–273 ns.
- **Memory.** Zones and buddy allocation with per-CPU pagesets, slab and magazine allocators, per-mm address spaces with ASIDs, a global LRU page cache with reverse mappings, kswapd reclaim, swap with entries encoded in the PTE, compaction and migration, 2 MiB and 1 GiB pages, an OOM killer with `oom_score_adj`, a memory cgroup. *Measured:* page fault 0.025 µs, a 16 MiB+ mapping 415 µs median, 7 leaf page tables per fork.
- **File systems and storage.** A VFS whose path walk is lock-free; ext4 read/write with extent trees, hashed directories, block and inode allocators, metadata checksums and a jbd2 journal with two-pass recovery; a block layer with request merging, scatter-gather chains and window-batched direct I/O over borrowed DMA buffers; page cache, readahead, a buffer cache. Plus tmpfs, hmdfs, procfs, sysfs, debugfs, tracefs, cgroupfs, devfs, inotify, ptys, xattrs, POSIX locks, memfd, pidfd and the new mount API. *Measured:* directory read 37.0 µs against the reference's 72.2 µs; 4 KiB write+fsync 1.24× ahead; 1 MiB buffered writes at 11.7 GiB/s; buffer-cache hit rate 99.1%.
- **IPC.** A complete binder (10,704 lines; it carries OpenHarmony's whole service mesh), unix sockets in stream, datagram and sequenced-packet modes, netlink, pipes, FIFOs, SysV semaphores, messages and shared memory, POSIX message queues, keyrings, eventfd, timerfd, signalfd, epoll in level and edge modes, io_uring, splice. *Measured:* pipe latency 3.69 µs; pipe throughput 3.7× and unix throughput 2.1× the reference's.
- **Networking.** A self-written TCP/IP stack: TCP with retransmission and congestion control, UDP, ICMP, ARP, IPv4 with defragmentation, routing, raw and packet sockets, a minimal IPv6 (neighbor discovery, ICMPv6, link-local addresses), netlink and uevents, loopback, virtio-net. *Measured:* loopback TCP latency 12.6 µs against 23.5 µs; loopback UDP 2.0× ahead.
- **Processes and security.** fork, clone and clone3 with copy-on-write; exec for ELF binaries and scripts; queued signals with siginfo; ptrace on riscv64 and x86_64, with register sets and single-step; kernel threads and coredumps; UTS, mount and PID namespaces; cgroup v2 with cpu, memory and pids controllers; rlimits; POSIX capabilities, an LSM framework, seccomp, `no_new_privs`; ashmem. *Measured:* fork 37–40 µs and exec 39–41 µs, within 5–19% of the reference.
- **Synchronization.** Spinlocks, rwlocks, reader-writer semaphores, a handoff mutex with a bounded anti-starvation path, `rt_mutex` with real priority-inheritance chains, condition variables, seqlocks, tree RCU, lock ordering enforced by types, a per-CPU pin type. *Verified:* 8 loom models, Kani, and 4 SPIN models over the futex, interrupt/preempt, lock-ordering and scheduler protocols.
- **Tracing, profiling, eBPF.** tracefs with per-CPU ring buffers, 100 events in 17 groups and event filters; kprobes and kretprobes that single-step in place; a function tracer that patches breakpoints in batches and needs no `mcount`; `perf_event_open`; an eBPF interpreter with a verifier, hash maps, and kprobe and tracepoint programs; kallsyms, dynamic debug, pstore, sysrq; hung-task, soft-lockup and NMI hard-lockup detectors; the in-tree `syscost` and `pbench` instruments. Every panic prints a validated call chain.
- **Architectures and drivers.** x86_64 (q35: the bzImage protocol, APIC with MSI-X, ACPI MADT bring-up, TSC clocksource with HPET fallback, FSGSBASE, lazy FPU, PCID), riscv64 (`virt`: Sv39/Sv48/Sv57, PLIC, `stimecmp`), aarch64 (`virt`: GICv3, a bundled device tree). virtio block (PCI and MMIO), network, GPU and input; serial, RTC, loop devices, a watchdog. 85% of `kernel/src`, measured outside the test tree, is architecture-independent.

## The type system does the work

These designs depend on Rust's type system or ownership model; a line-by-line port cannot arrive at them. Each carries a number from the tree's own instruments.

- **Typed timers (D-19).** One-shot and periodic arming are separate constructors, deadlines are typed by clock domain, scoped guards own timer ids. Mixed-clock comparisons, periodic re-arm mistakes and double delivery do not compile. Lock hold per arm: 697 ns.
- **Lock ordering as types (D-11).** Lock classes are zero-sized key types; a permitted nesting is a trait implementation, and a held guard mints the proof a nested acquisition consumes. Reverse-order acquisition does not compile, at zero runtime cost.
- **One timekeeping anchor.** The vDSO data page holds the timekeeping state, and the kernel's clock read runs the same sequence protocol over the same words. Kernel and userspace reads agree bit for bit — 480,000 adjacent pairs checked, zero disagreements — and userspace `clock_gettime` completes without a syscall.
- **Deferred page-table frees proved by epoch.** The TLB-shootdown IPI is fire-and-forget; a per-CPU counter advanced at the end of the flush handler proves a full flush completed. A freed table waits on two atomic loads and no extra IPI.
- **A lock-free path walk.** Per-component reads run behind a typed claim on per-CPU reader banks; writers publish to the other bank and retire through a deferred-free ring. Negative lookups are memoized against the parent directory's mutation generation, so a stale miss cannot outlive a rename: 475,000 negative hits and 963,000 stale normalizations, zero stale answers.
- **The per-CPU pin.** `percpu::pin()` disables preemption and only then reads the CPU number; its guard is `!Send` and lends this CPU's element for exactly the window in which it is valid. A per-CPU access cannot escape the window it depends on.
- **One storage per CPU identity.** `current` has a single owner on each architecture. The two-slot form, and the desynchronization that comes with it, does not exist.
- **An NMI handler with no unchecked access (D-35).** The x86_64 hard-lockup detector — handler, streak logic, stack walker, printer — is `#![forbid(unsafe_code)]`; its only raw-pointer entry is one arch thunk.

## Safety, metered

`unsafe` lives in 21 audited per-subsystem `unsafe.rs` files, in one further file (`mm/vmap_stack.rs`, 7 lines), and in the test tree. 426 files carry `#![forbid(unsafe_code)]`, so an `unsafe` written outside the audited set does not compile; a repository-wide gate checks the boundary, and CI requires a ledger row for every `unsafe` region.

| Series | Count | Lines | Share |
|---|---:|---:|---:|
| `unsafe { … }` blocks | 1,366 | 4,085 | 1.07% |
| `unsafe fn` / `unsafe impl` bodies | 176 | 342 | 0.09% |
| **Total** | | **4,427** | **1.16%** |

Share of the 382,470 physical lines of `kernel/src` outside `tests/`. Every region is statement-granular — code sits inside `unsafe` only where the compiler insists (E0133) — and 2,804 `SAFETY:` comments name the invariant each region holds. The floor is the architecture edge: `arch/unsafe.rs` holds 2,362 of the 4,427 lines.

**The defect record.** Of 35 memory-corruption-class bugs adjudicated across the project, 24 had their defect inside an audited `unsafe` block, architecture assembly or an unsafe interior. 11 were in safe code — every one an ownership, reference-count, lock-protocol or stack-depth decision that safe Rust does not type-check. No pointer-expression defect (indexing overrun, iterator invalidation, format string, wild pointer arithmetic) has appeared in safe code.

**The proofs.** 164 Kani proofs cover the core `unsafe` primitives for all inputs; 1,190 host-side tests, 118 of them property-test suites, run in CI; loom enumerates 8 scenarios including the handoff mutex, the PI chain and the timers; 4 SPIN models cover the futex, interrupt/preempt, lock-ordering and scheduler protocols; Miri runs nightly.

The claim is not "mostly safe". It is: this is exactly what the `unsafe` surface is, where it concentrates, and which tool watches each part. [Evidence ledger](docs/architecture/safety-and-performance.md) · [unsafe verification ledger](docs/development/unsafe-verification.md) · [defect taxonomy](https://topkernel.github.io/Rux/en/security/taxonomy.html).

## Performance

Every row: Rux and the reference kernel on one host, one QEMU/KVM configuration, one image and one set of static binaries, alternating boots. Rows marked † are measured against the same binaries running natively — a harder bar.

| Suite | Rux against the reference kernel |
|---|---|
| **lmbench** | **Ahead:** semaphore **11.5×**, context switch **9.8–10.1×**, pipe latency **7.0×**, pipe bandwidth **3.7×**, unix bandwidth **2.1×**, loopback UDP **2.0×**, loopback TCP **1.86×**, unix latency 1.4×, `fstat` 1.3×, page fault **2.8×**†, page-cache read **1.45–1.54×**†. **Behind:** file creation and deletion 15–21×, `open` 1.71×, `read` 1.55×, `write` 1.30×, `stat` 1.13×. **At parity or ahead:** null syscall, fork, exec |
| **Geekbench 5** | **2440** single-core and **7709** multi-core, against a 4-CPU-pinned reference at 2165 and 7027 — **113% and 110%** |
| **fio 3.36** | 4 KiB write+fsync **1.24× ahead**; 1 MiB buffered writes **11.7 against 9.4 GiB/s**; direct 1 MiB reads and writes 0.83× |
| **rt-tests** | hackbench **1.06–1.16× ahead** in all three forms; cyclictest under SCHED_OTHER **1.5× ahead** on average; under SCHED_FIFO the minimum latency is lower in every pass and the average 1.15–1.3× behind; `pi_stress` clean through 273k–383k priority inversions |

Full boards: [lmbench](https://topkernel.github.io/Rux/performance/lmbench.html) · [Geekbench](https://topkernel.github.io/Rux/performance/geekbench.html) · [fio](https://topkernel.github.io/Rux/performance/fio.html) · [rt-tests](https://topkernel.github.io/Rux/performance/rttests.html) · [microbenchmarks](https://topkernel.github.io/Rux/performance/microbench.html)

## Verification

| Class | Scale |
|---|---|
| LTP compatibility list | **1,139 of 1,869** |
| In-kernel suite | **2,601 riscv64 · 2,414 x86_64** cases, green at every merge |
| Per push (CI) | three-architecture build · mirror-sync check · unsafe-ledger gate · 1,190 host tests · the riscv64 suite under QEMU |
| Nightly (CI) | 164 Kani proofs · 4 SPIN models · 8 loom scenarios · Miri |
| Data integrity | fio `--verify`, e2fsck, hard-kill persistence batteries |
| Unattended fleet | `scripts/test/suite.sh`: probes, soaks, memory pressure, monkey churn, filesystem fuzzing, LTP integration |
| One-command pipeline | `make ci`: build, test-suite binaries, images, boot regression (Ubuntu, OpenHarmony), LTP full scan, stress classes |

Reports: [test index](https://topkernel.github.io/Rux/testing/index.html).

## The merge gate

Every line of the kernel, its documentation and its test harness is written by AI agents. People set the goals, review the architecture and hold the gate. Agents work in parallel, one git worktree per task, and pass the same gate as anyone else.

A merge is judged on correctness and performance together, in four steps: a build on two architectures (three for architecture changes), a boot regression, the full in-kernel suite, and a performance gate measured with the in-tree tools against a table of accepted baselines. Six subsystems — allocation and reclaim, scheduling, filesystem hot paths, interrupt paths, IPC, binder — carry their own guarded bands, and a change that touches one reports it. A change whose performance effect cannot be measured ships the instrument that measures it.

x86_64 under KVM is the primary platform for development, testing and measurement; riscv64 and aarch64 are build and regression gates. Every performance claim carries a same-rig number and names the tree it was measured on. Every divergence is registered. Negative results stay in the record.

## What is not finished

- **LTP:** 1,139 of 1,869. Several hundred cases still fail.
- **File metadata paths:** file creation and deletion 15–21× behind, `open` 1.71×, `read` 1.55×. Each row carries a measured decomposition of the gap.
- **Direct I/O:** 1 MiB streams at 0.83× of the reference.
- **The `unsafe` floor:** 1.16% remains, concentrated at the architecture edge, and still depends on human review of the audited files.
- **Formal verification:** Kani covers the core `unsafe` primitives, not every path.
- **Absent facilities:** KASLR, an IOMMU, netfilter, and working network, IPC and user namespaces.
- **The AI working model** at 450,000 lines is under observation, not settled.

## Quickstart

```bash
# Toolchain: Rust nightly, QEMU; musl cross-tools bundled under toolchain/
make build                   # kernel (default riscv64)
make user rootfs             # userspace + minimal rootfs image
make run                     # boot to a shell
PLATFORM=x86_64 make build   # x86_64 / aarch64
DEBUG=1 make build           # compile-time debug features (see below)
make test                    # the in-kernel suite
make verify                  # sync check, unsafe gates, host tests, Tier-1 performance gate
make ubuntu-run              # boot the Ubuntu desktop
make oh-run                  # boot OpenHarmony to the launcher
scripts/test/suite.sh --mode all   # the unattended fleet
make ci                      # the full pipeline in one command, unattended
```

The serial console is the primary log (`console=ttyS0`); on panic the trap printer emits epc/ra/sp/badaddr and stack words for `riscv64-linux-gnu-addr2line`. The release kernel carries the always-on interfaces — tracefs, sysrq, kallsyms, the `/proc` debug files (per-task stack and wchan) and, on x86_64, the NMI hard-lockup watchdog — and no armed debug facility. `DEBUG=1 make build` merges `kernel/configs/debug.toml` and turns on the working debug set: lock-owner stamps, symbolized per-task backtraces, kprobes and the function tracer, the hung-task and soft-lockup detectors, the deadlock last-gasp bundle. `DRILL=<name>` builds in exactly one synthetic wedge for detector drills.
[Getting started](https://topkernel.github.io/Rux/guides/getting-started.html) walks a first session end to end.

## Contributing

Pull requests are welcome, human or machine; the bar does not distinguish.
Build on three architectures, keep the suite green, keep performance rows in band or attach the numbers that improved, keep the integrity batteries clean. If a patch makes the kernel faster — show the rig.
