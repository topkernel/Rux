# Rux

<div align="center">

**A Linux ABI-compatible operating-system kernel, written from scratch in Rust by AI agents.**

Every line — the design, the code, the tests, the debugging, the performance work — is
produced by autonomous AI agents; people set the goals and review what gets merged.
Unmodified Ubuntu boots to a desktop. Unmodified OpenHarmony boots to its applications.
No patches, no recompiles, no shims.

**454,000 lines · 3 architectures · 349 system calls · 1.3% `unsafe` · LTP 1,139 / 1,869**

[![Rust](https://img.shields.io/badge/Rust-nightly-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-x86__64%20%7C%20riscv64%20%7C%20aarch64-informational.svg)](#architecture)
[![Tests](https://img.shields.io/badge/tests-LTP%201%2C139%20%C2%B7%20suite%202%2C706-brightgreen.svg)](#what-runs)
[![unsafe](https://img.shields.io/badge/unsafe-1.3%25%20%C2%B7%2021%20audited%20files-orange.svg)](#safety)
[![Docs](https://img.shields.io/badge/reports-topkernel.github.io%2FRux-2EA043.svg)](https://topkernel.github.io/Rux/en/)

Documentation: **[English](https://topkernel.github.io/Rux/en/)** · **[中文](https://topkernel.github.io/Rux/)**

<img src="docs/images/oh-boot-to-clock-2026-12-09-realtime.gif" width="720" alt="Terminal on the host: make oh-run builds the kernel, the VM starts, OpenHarmony boots to its lock screen, a swipe unlocks it, and the clock application opens from a tap on its icon">

<sub>`make oh-run`: the build at 6× speed, then real time from the kernel banner on — the VM starts, OpenHarmony comes up to its lock screen, a swipe unlocks it, the clock opens.</sub>

<img src="docs/images/ubuntu-desktop-2026-12-10.gif" width="720" alt="Terminal on the host: make ubuntu-run builds the kernel, the VM starts, Ubuntu 24.04 boots to the login screen, and after signing in the welcome wizard runs and shell commands are typed in a graphical terminal">

<sub>`make ubuntu-run`: the same take for Ubuntu 24.04 — the build at 10× speed, the boot sped up, the login, the welcome wizard, the shell commands and the mouse work near real time.</sub>

</div>

---

## Design

Rux takes the kernel ABI as its specification. Syscall numbers and semantics, ELF loading with interpreter and auxv, futex with priority inheritance and robust lists, the IPC interfaces, the ext4 on-disk format and the procfs, sysfs and tracefs layouts are fixed, and the acceptance test is an unmodified distribution image. Inside that boundary nothing is inherited: each subsystem is designed against its own requirements, and a departure from the mainstream design is kept only when compatibility is intact, the affected test families pass and no upper-layer software breaks. **38 departures** are registered with that evidence. Safety and performance are properties of the same code: what a C kernel checks at run time is here a compile error, and every merge is measured against the reference kernel.

→ [Design tenets and the divergence register](https://topkernel.github.io/Rux/en/architecture/design.html)

## Architecture

`kernel/` is 784 files and 453,501 lines, 97% of them Rust. One tree serves x86_64 (q35), riscv64 (`virt`) and aarch64 (`virt`); **85%** of it is architecture-independent.

- **Scheduler.** A single global run queue ordered by five scheduling classes — stop, deadline (EDF with CBS), real-time FIFO/RR, fair, idle. There are no per-CPU queues, no load balancer and no task migration. Entities embed their rb-tree node, so the queue lock covers no allocation. Kernel stacks are 16 KiB behind a guard page. *Measured:* pick 89–98 ns, lock hold 241–273 ns, context switch 1.23 µs.
- **Memory.** Zones and buddy allocation with per-CPU pagesets, slab and magazine allocators, per-mm address spaces with ASIDs, a global LRU page cache with reverse mappings, kswapd reclaim, swap entries encoded in the PTE, 2 MiB and 1 GiB pages, an OOM killer and a memory cgroup. *Measured:* page fault 0.025 µs — 2.8× faster than the same binary running natively.
- **File systems.** A VFS whose path walk takes no lock: per-component reads run behind a typed claim on per-CPU reader banks, writers publish to the other bank and retire through a deferred-free ring, and negative entries are memoized against the parent's mutation generation. ext4 with extent trees, htree directories, metadata checksums and a jbd2 journal. *Measured:* 475,000 negative lookups with zero stale answers; 1 MiB buffered writes at 11.7 GiB/s; buffer-cache hit rate 99.1%.
- **IPC.** A complete binder implementation (10,704 lines; it carries OpenHarmony's whole service mesh), unix sockets in stream, datagram and sequenced-packet modes, netlink, pipes, SysV IPC, epoll in level and edge modes, io_uring, splice. *Measured:* pipe latency 3.69 µs, pipe bandwidth 3.7× and unix bandwidth 2.1× the reference kernel's.
- **Networking.** A TCP/IP stack written in the tree: TCP with retransmission and congestion control, UDP, ICMP, ARP, IPv4 defragmentation, a minimal IPv6, over virtio-net and loopback. *Measured:* loopback TCP latency 12.6 µs against 23.5 µs.
- **Processes.** fork, clone3 and exec with copy-on-write, queued signals with siginfo, ptrace with register sets and single-step, UTS, mount and PID namespaces, cgroup v2 with cpu, memory and pids controllers, capabilities, an LSM framework, seccomp. *Measured:* fork 37–40 µs and exec 39–41 µs, within 5–19% of the reference.
- **Synchronisation.** Spinlocks, rwlocks, a handoff mutex with a bounded anti-starvation path, `rt_mutex` with priority-inheritance chains, seqlocks, tree RCU. *Verified:* 12 loom scenarios over the sleep-mutex handoff state machine and 4 SPIN models over the futex, interrupt/preempt, lock-ordering and scheduler protocols.

→ [Scheduler](https://topkernel.github.io/Rux/en/architecture/scheduler.html) · [Memory](https://topkernel.github.io/Rux/en/architecture/memory.html) · [File systems](https://topkernel.github.io/Rux/en/architecture/filesystem.html) · [IPC](https://topkernel.github.io/Rux/en/architecture/ipc.html) · [Boot and the port layer](https://topkernel.github.io/Rux/en/architecture/boot.html)

## What the type system rules out

These designs rest on Rust's type system or ownership model; a line-by-line port cannot arrive at them. In each, a class of bug is a compile error rather than a code-review finding.

- **Lock ordering as types (D-11).** A lock class is a zero-sized marker type, a permitted nesting is a trait implementation, and a held guard mints the proof token that a nested acquisition consumes. Reverse-order acquisition does not compile, at zero run-time cost.
- **Typed timers (D-19).** One-shot and periodic arming are separate constructors, deadlines are typed by clock domain, and scoped guards own timer ids. Mixed-clock comparisons, periodic re-arm mistakes and double delivery do not compile. Lock hold per arm: 697 ns.
- **One timekeeping anchor.** The vDSO data page holds the timekeeping state, and the kernel's clock read runs the same sequence protocol over the same words. Kernel and user reads agreed on 480,000 adjacent pairs; `clock_gettime` needs no syscall.
- **Deferred page-table frees by epoch.** The TLB shootdown IPI is fire-and-forget; a per-CPU counter advanced at the end of the flush handler certifies a completed flush. A freed table waits on two atomic loads and no extra IPI.
- **An NMI handler under `#![forbid(unsafe_code)]` (D-35).** The x86_64 hard-lockup detector — handler, streak logic, stack walker, printer — has a single raw-pointer entry, one arch thunk.

→ [The register of Rust-native designs, with measurements](https://topkernel.github.io/Rux/en/architecture/design.html)

## Performance

Rux against the reference kernel: one host, one QEMU/KVM configuration, one image and one set of binaries, alternating boots.

| Suite | Result |
|---|---|
| **Geekbench 5** | **2440** single-core and **7709** multi-core, against 2165 and 7027 — **113% and 110%** |
| **lmbench** | **19 of 29** tests ahead: semaphore **11.5×**, context switch **9.8–10.1×**, pipe latency **7.0×**, pipe bandwidth **3.7×**, unix bandwidth **2.1×** |
| **fio 3.36** | 4 KiB write+fsync **1.24×** ahead; 1 MiB buffered writes **11.7** against 9.4 GiB/s |
| **rt-tests** | hackbench **1.06–1.16×** ahead; `pi_stress` clean through 383k priority inversions |

Behind: file creation and deletion 15–21×, `open` 1.71×, `read` 1.55×, `write` 1.30×, `stat` 1.13×. Each row carries a measured decomposition of the gap.

→ [All boards](https://topkernel.github.io/Rux/en/performance/index.html) · [lmbench](https://topkernel.github.io/Rux/en/performance/lmbench.html) · [Geekbench](https://topkernel.github.io/Rux/en/performance/geekbench.html) · [fio](https://topkernel.github.io/Rux/en/performance/fio.html) · [rt-tests](https://topkernel.github.io/Rux/en/performance/rttests.html)

## Safety

`unsafe` is **1.3%** of the kernel — 4,771 of the 374,683 lines under `kernel/src` outside the test tree, counted by `scripts/tcb_ledger.py`: the 4,056 lines inside `unsafe` blocks (1.1%) and the bodies of `unsafe fn` and `unsafe impl`. All but 7 regions of it sit in **21 audited files**, one per subsystem plus one at the root; the 7, in `io_uring/mod.rs` and `mm/vmap_stack.rs`, are what the mainline gate (`scripts/gate_unsafe_mainline.py`) reports. **349 files** carry `#![forbid(unsafe_code)]`, so an `unsafe` block written there does not compile, and a repository gate checks where the keyword may appear. Every region is statement-granular: code stands inside `unsafe` only where the compiler insists (E0133), and a `SAFETY:` comment names the invariant each region holds.

The claim is checked four ways: **166 Kani proofs** cover the core `unsafe` primitives, 16 of them with a loop bound; **1,190 host-side tests**, 118 of them property-test suites, run in CI; **loom** enumerates the interleavings of the sleep-mutex handoff state machine in 12 scenarios, 2 of them with a planted defect the model has to report; **4 SPIN models** cover the futex, interrupt/preempt, lock-ordering and scheduler protocols, and Miri runs nightly.

The defect record is kept without exceptions. Of 35 memory-corruption bugs adjudicated, 24 had their defect inside an audited `unsafe` block, architecture assembly or an unsafe interior. 11 were in safe code, each an ownership, reference-count, lock-protocol or stack-depth decision that safe Rust does not type-check. No pointer-expression defect — indexing overrun, iterator invalidation, wild pointer arithmetic — has appeared in safe code.

→ [Safety ledger](https://topkernel.github.io/Rux/en/security/index.html) · [Defect taxonomy](https://topkernel.github.io/Rux/en/security/taxonomy.html) · [Formal proofs](https://topkernel.github.io/Rux/en/security/formal.html) · [The `unsafe` boundary](https://topkernel.github.io/Rux/en/security/unsafe.html)

## What runs

Compatibility is proved by booting, not by a syscall list.

| Boots unmodified | How far it gets |
|---|---|
| **Ubuntu 22.04** | GNOME Shell desktop on x86_64 and riscv64; the boot chain passes a 2,100 s, 4-CPU, zero-panic gate |
| **Ubuntu 24.04** | systemd 255 to the multi-user and graphical targets |
| **OpenHarmony** | 135+ services through to an interactive launcher and applications |

**349 system calls** on the asm-generic table · **LTP 1,139 / 1,869** · a **2,706-case** in-kernel suite, green at every merge


Not finished: file metadata paths, several hundred LTP cases, direct I/O at 0.83×, KASLR, an IOMMU, netfilter, working network, IPC and user namespaces.

→ [LTP](https://topkernel.github.io/Rux/en/testing/ltp.html) · [Stability and stress](https://topkernel.github.io/Rux/en/testing/stability.html) · [Roadmap](https://topkernel.github.io/Rux/en/progress/roadmap.html)

## Debugging

The release kernel always answers: tracefs with per-CPU ring buffers (100 events in 17 groups), sysrq, kallsyms, pstore, per-task stacks and wchan under `/proc`, the NMI hard-lockup detector on x86_64, and a validated call chain on every panic. `DEBUG=1 make build` compiles in kprobes and kretprobes that single-step the displaced instruction at its own address — no out-of-line buffer, no instruction-length decoder — a function tracer that patches breakpoints in batches and needs no `mcount`, the hung-task and soft-lockup detectors, lock-owner stamps and the deadlock last-gasp bundle.

```bash
cd /sys/kernel/tracing
echo 'p:myprobe <symbol> arg0' > kprobe_events     # symbol names: /proc/kallsyms
echo 'r:myret  <symbol> $retval' > kprobe_events
echo 1 > events/kprobes/myprobe/enable
cat trace
```

→ [Debugging index](https://topkernel.github.io/Rux/en/debugging/index.html) · [Tracepoints](https://topkernel.github.io/Rux/en/debugging/tracepoints.html) · [kprobes and the function tracer](https://topkernel.github.io/Rux/en/debugging/dynamic.html) · [Lockup detectors](https://topkernel.github.io/Rux/en/debugging/lockup.html) · [Panics](https://topkernel.github.io/Rux/en/debugging/panic.html) · [Performance analysis](https://topkernel.github.io/Rux/en/debugging/perf.html)

## How it is built

Every line of the kernel, its documentation and its test harness is written by AI agents; people set the goals, review the architecture and hold the merge gate. Agents work in parallel, one worktree per task, and pass the same gate as anyone else. A merge is judged on correctness and performance together: a build on three architectures, a boot regression, the full in-kernel suite, and a performance gate measured with in-tree tools against accepted baselines. Six subsystems — allocation and reclaim, scheduling, filesystem hot paths, interrupt paths, IPC, binder — carry guarded bands, and a change whose performance effect cannot be measured ships the instrument that measures it.

→ [Development guide and the merge gate](https://topkernel.github.io/Rux/en/guides/development.html)

## Getting started

```bash
# Toolchain: Rust nightly, QEMU; musl cross-tools are bundled under toolchain/
make build                    # kernel (default riscv64; PLATFORM=x86_64 or aarch64)
make user rootfs && make run  # minimal rootfs, boot to a shell
make test                     # the in-kernel suite
make ubuntu-run               # Ubuntu 24.04 desktop (x86_64 + KVM)
make oh-run                   # OpenHarmony to its applications
make ci                       # build, tests, images, boot regression, LTP scan, stress
```

The Ubuntu 22.04 GNOME desktop boots with `UBUNTU_IMG=work/gnome-x86.img UBUNTU_INIT=/sbin/runit make ubuntu-run`. The serial console is the primary log (`console=ttyS0`).

| New here? | Start with |
|---|---|
| **First session** | [Getting started](https://topkernel.github.io/Rux/en/guides/getting-started.html) — toolchain, images, serial console, debug flags |
| **Read the code** | [Architecture map](https://topkernel.github.io/Rux/en/architecture/structure.html) · [Design tenets](https://topkernel.github.io/Rux/en/architecture/design.html) |
| **Change the kernel** | [Development guide and the merge gate](https://topkernel.github.io/Rux/en/guides/development.html) · [Configuration](https://topkernel.github.io/Rux/en/guides/configuration.html) |
| **What changed** | [Changelog](https://topkernel.github.io/Rux/en/progress/changelog.html) · [Roadmap](https://topkernel.github.io/Rux/en/progress/roadmap.html) |

Pull requests are welcome, human or machine; the bar does not distinguish.
