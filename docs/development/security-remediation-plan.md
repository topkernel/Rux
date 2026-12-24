# Security remediation plan — the feature gap to the reference kernel

*Status: plan, 2026-12-24. State read from main at ee6d9e247. Companion
documents: [security-posture.md](security-posture.md) (the per-surface
posture ledger), [../architecture/security-design.md](../architecture/security-design.md)
(the six-layer model),
[../architecture/safety-and-performance.md](../architecture/safety-and-performance.md) §5
(the gaps register).*

User directive (2026-12-24): list the reference kernel's major security
features, state Rux's status for each, and make closing the gap the next
phase's work. This document is that list and that plan. Public material
(the site, the course) shows the gap as a plain list and says it closes
as the project progresses; the item-by-item state lives here.

---

## 1. How the list was built

- **Reference side**: the Kconfig symbols of the reference tree (6.6) —
  `security/Kconfig`, `security/Kconfig.hardening`, the per-LSM and the
  integrity Kconfigs, `mm/Kconfig`, `lib/Kconfig.{kasan,kcsan,kfence,ubsan,debug}`,
  `arch/x86/Kconfig`, `kernel/bpf/Kconfig`, `net/netfilter/Kconfig`,
  `crypto/Kconfig`, `drivers/md/Kconfig` — plus the behavior that has no
  Kconfig switch: the sysctls, the mount flags, the protected-link rules
  and the ptrace access rules.
- **Rux side**: every item was read in the current tree. A path names
  the file that carries the behavior. Line numbers are left out because
  they move.
- **Status values**:
  - **present** — the behavior matches the reference for the cases the
    images exercise.
  - **partial** — the mechanism exists with a named limit.
  - **absent** — no implementation.
  - **n/a** — Rux has no such surface (nothing to sign, no interface to
    restrict).

---

## 2. Summary

88 rows: **22 present, 20 partial, 43 absent, 3 n/a.**

Four of the 43 absent rows are surfaces Rux does not expose at all
(physical-memory and MSR device nodes, userfaultfd / modify_ldt /
vsyscall, the usermode helper, the firmware-loading fallback). They are
gaps only in the sense that the feature is missing; they also remove
attack surface, and §5 says what has to ship with them if they ever land.

What is already at or near parity: discretionary access control with
full POSIX ACLs, the set-id and sticky bits, capabilities (about 100
check sites covering 32 of the 41 constants), `no_new_privs` /
securebits / ambient capabilities, the boundary hardware (SMAP, SMEP,
MPK, CR0.WP, NX), user NX, page zeroing before mapping, the four
information-restriction sysctls, `openat2` resolve flags, keyrings,
memfd seals, cgroup cpu/memory/pids, ext4 and journal checksums, and a
privileged-only eBPF with a verifier.

---

## 3. The comparison

### 3.1 Access control and privilege

| Feature | Status | Evidence and limit |
|---|---|---|
| Discretionary access control (mode bits, owner checks) | present | `fs/permission.rs`, `fs/vfs.rs` |
| POSIX ACLs, access and default | present | `fs/posix_acl.rs`, evaluated from `fs/permission.rs`; the default list is applied on create in `fs/vfs.rs`; ext4 stores `system.posix_acl_access` / `_default` (`fs/ext4/xattr.rs`); other filesystems keep ACLs in memory only |
| Extended-attribute namespaces with permission checks | present | `fs/xattr.rs` (`may_set`): `user.*` needs write access, `trusted.*` needs `CAP_SYS_ADMIN`, `security.*` needs `CAP_SYS_ADMIN` (`security.capability`: `CAP_SETFCAP`), `system.*` is the two ACL names |
| setuid / setgid / sticky bits | present | exec honors `S_ISUID` / `S_ISGID` (`syscall/process.rs`); mkdir inherits setgid; `check_sticky` in `fs/vfs.rs` guards unlink, rmdir and rename; chown and fchown clear the set-id bits |
| set-id bits cleared on write | absent | no equivalent of the reference's `file_remove_privs` in any write or truncate path |
| Mount flags `nosuid` / `noexec` / `nodev` | partial | parsed and reported through statfs (`ST_NOSUID` …); `is_nosuid` / `is_noexec` in `fs/mount.rs` have no consumer: exec, executable `mmap` and device-node open never consult them |
| Capabilities | present | 41 constants (`security/capability.rs`); about 100 `capable()` sites covering 32 of them; the other 9 belong to subsystems Rux does not have (audit, MAC, checkpoint/restore, leases, suspend blocking, net broadcast) |
| File capabilities on exec | absent | `security.capability` can be written; exec derives the cap sets from the uid only (`exec_capability_sets` in `process/task.rs`) |
| `no_new_privs`, securebits, ambient capabilities, bounding set | present | `sys_prctl` in `syscall/process.rs` |
| seccomp | partial | classic-BPF subset, STRICT and FILTER modes, SIGSYS on a violation; one filter per task and a new one replaces the old; `TSYNC` is accepted and not applied; `RET_TRAP`, `RET_LOG` and `RET_USER_NOTIF` are not implemented; no siginfo (`si_callno`) |
| LSM framework | partial | `security/lsm.rs`: seven hooks (Capable, SignalSend, InodePermission, Execve, IpcPermission, Mount, Umount); the capability LSM is the only module registered |
| SELinux | absent | `fs/selinuxfs.rs` is a compat mount: `enforce` reads 0, policy writes are discarded; no policy engine |
| AppArmor, Smack, TOMOYO | absent | — |
| Landlock | absent | the three syscalls return ENOSYS (`syscall/file.rs`) |
| Yama | absent | no `ptrace_scope` |
| Lockdown, LoadPin, SafeSetID, BPF-LSM | absent | — |
| ptrace and `/proc/<pid>` access rules | partial | `ptrace_may_access` in `process/ptrace.rs`: same uid or `CAP_SYS_PTRACE`, no dumpable check; `/proc/<pid>/environ` is gated at open (`fs/procfs/mod.rs`); there is no `/proc/<pid>/mem` |
| Non-dumpable after a privilege change | absent | exec never writes `task.dumpable`; only fork inheritance and `PR_SET_DUMPABLE` do |
| Audit subsystem | absent | no audit netlink protocol; `CAP_AUDIT_*` are never checked |
| Process accounting (`acct`) | partial | `CAP_SYS_PACCT`-gated and path-validated; no records are written |
| fanotify permission events | absent | ENOSYS; inotify is present (`fs/inotify`) |
| Protected symlinks / hardlinks / fifos / regular files | absent | no `fs.protected_*` sysctl and no equivalent rule |
| Core dump policy | partial | file-backed cores under `RLIMIT_CORE` (`process/coredump.rs`); `core_pattern` has no pipe form; no `suid_dumpable` |
| `hidepid` | absent | accepted as a procfs option key, not enforced |
| `openat2` resolve flags | present | `sys_openat2` in `syscall/file.rs` |
| Signal, scheduling and IPC permission checks | present | `can_send_signal` in `security/mod.rs`; `may_change_sched_of` in `syscall/sched.rs`; `ipc_check_permissions` in `ipc/util.rs` (matches the effective gid only, not supplementary groups) |

### 3.2 Address space and memory

| Feature | Status | Evidence and limit |
|---|---|---|
| KASLR | absent | riscv64 and aarch64 carry an offset field fixed at 0 (`arch/*/mm/memory_layout.rs`); x86_64 has a fixed entry; no entropy source at boot |
| User address randomization | absent | `process/exec.rs`: PIE base at 2/3 of `TASK_SIZE`, stack top at `USER_END`, brk at the end of the image; all fixed |
| `mmap_min_addr` | partial | `MIN_MAP_ADDR` is 4 KiB with no sysctl; enforced on the mmap hint path only, `MAP_FIXED` has no floor (`arch/x86_64/mm/mm_ops.rs`) |
| Kernel text and rodata write protection | absent | `CR0.WP` is set; no permission tightening after init; the image is writable without NX on x86_64 |
| User NX (`PT_GNU_STACK`) | present | `process/exec.rs` |
| SMAP and SMEP | present | x86_64: `arch/x86_64/cpu.rs`, `arch/x86_64/mod.rs`; riscv64 keeps SUM at 0; aarch64 has no PAN on the current target and the kernel can dereference user addresses directly (`arch/aarch64/uaccess.rs`) |
| KPTI | absent | one set of page tables (comment in `arch/x86_64/mm/mmu_init.rs`) |
| Speculative-execution mitigations (retpoline, IBRS, IBT, SSBD) | absent | no access to `IA32_SPEC_CTRL` or `IA32_ARCH_CAPABILITIES` anywhere |
| UMIP | absent | `CR4.UMIP` is never set |
| Memory protection keys | present | `arch/x86_64/mpk.rs` |
| Compiler stack protector, shadow call stack | absent | no rustc flag for either; the kernel-stack canary is the constant `STACK_CANARY` in `process/task.rs` |
| Kernel stack guard, overflow detection, IRQ stack | partial | x86_64: guard pages and a detector page (`mm/vmap_stack.rs`) and a per-CPU hardirq stack (`arch/x86_64/smp.rs`); riscv64 and aarch64 use the buddy-carve path without guard pages |
| Control-flow integrity | absent | — |
| Zeroing of pages handed to user space | present | zeroed before mapping (`arch/x86_64/mm/mm_ops.rs`); nothing is zeroed on free |
| Allocator hardening | absent | `mm/small_alloc.rs`: the freelist is a plain index, no redzone, no quarantine, no page-allocator randomization; double-free detection exists; poison-on-free only under `slub_debug` |
| Hardened usercopy | partial | `access_ok` bounds only, no per-object region |
| Bounds checking and list hardening | present | the language: bounds-checked indexing and ownership in safe code |
| Refcount hardening | partial | page and frame refcounts are plain atomics |
| Arithmetic checks in release builds | absent | overflow checks and debug assertions are off in release; `-Z ub-checks=no` |
| TLB shootdown before the data-frame free | partial | known window for multi-threaded address spaces (gaps register §5) |
| Kernel random numbers | partial | getrandom and `/dev/urandom`: ChaCha20 keyed from the timer, jiffies, a boot counter and a stack address (`syscall/misc.rs`); no hardware entropy source; `AT_RANDOM` comes from a time-seeded LCG (`process/exec.rs`); `entropy_avail` is a constant |

### 3.3 Isolation and resource limits

| Feature | Status | Evidence and limit |
|---|---|---|
| Namespaces | partial | PID and UTS are real; mount: a per-namespace copy of the mount table, no propagation; IPC: objects are scoped per namespace, no per-namespace limits; user: `uid_map` / `gid_map` only, grants no capabilities, and `capable()` is not namespace-aware (`process/ns.rs`, `process/idmap.rs`); net is a stub; cgroup is accepted as a no-op; time is absent |
| cgroup v2 | partial | cpu, memory and pids controllers (`sched/cgroup.rs`); the delegation check on `cgroup.procs` is in `fs/cgroup.rs`; no v1 `release_agent` |
| Resource limits | partial | `NOFILE`, `AS`, `DATA`, `STACK`, `CORE`, `MEMLOCK`, `CPU`, `FSIZE` enforced; the `NPROC` check is compiled out (`if false &&` in `process/fork.rs`); `LOCKS` is not enforced |
| Disk quotas | absent | `quotactl` returns ENOTSUP |

### 3.4 Integrity and the boot chain

| Feature | Status | Evidence and limit |
|---|---|---|
| Secure boot, EFI, lockdown | absent | direct-kernel boot; no EFI subsystem |
| Module signature | n/a | the module syscalls are a registry; no code is loaded (`kernel/src/module`) |
| kexec and its signature | n/a | ENOSYS |
| IMA, EVM | absent | — |
| Device-mapper: verity, integrity, crypt | absent | — |
| fs-verity | absent | — |
| Filesystem encryption | absent | — |
| Keyrings | partial | `add_key` / `request_key` / `keyctl` (`ipc/keys.rs`); no quotas, no `request-key` upcall, no trusted or encrypted keys |
| TPM | absent | — |
| usermode helper | absent | no `call_usermodehelper`; also removes the surface |
| Firmware-loading fallback | absent | also removes the surface |
| Hibernation | absent | sysfs stub only |
| ext4 metadata checksums, journal checksums | present | `fs/ext4/csum.rs`, `fs/jbd2` |

### 3.5 Crypto and networking

| Feature | Status | Evidence and limit |
|---|---|---|
| Kernel crypto API, `AF_ALG` | absent | only crc32c and the directory hash exist |
| IPsec (XFRM, ESP, AH) | absent | — |
| kernel TLS, WireGuard | absent | — |
| netfilter (nftables), connection tracking, NAT | absent | no hook between validation and dispatch in `ip_rcv` (`net/ipv4/mod.rs`) |
| Socket filters | absent | `SO_ATTACH_FILTER` is accepted and ignored (`syscall/network.rs`); `SO_ATTACH_BPF` does not exist |
| TCP denial-of-service resistance (syncookies, challenge ACK, `rp_filter`) | absent | — |
| Privileged ports and raw sockets | present | `CAP_NET_BIND_SERVICE` (`syscall/network.rs`), `CAP_NET_RAW` (`net/raw.rs`) |
| eBPF | partial | `kernel/src/bpf`: verifier and interpreter, hash / array / perf-event-array / prog-array maps, tracepoint and kprobe programs, six helpers; every command needs `CAP_BPF` or `CAP_SYS_ADMIN`; no JIT, no networking or LSM program types |

### 3.6 Information exposure and attack surface

| Feature | Status | Evidence and limit |
|---|---|---|
| `kptr_restrict`, `dmesg_restrict`, `perf_event_paranoid`, `unprivileged_bpf_disabled` | present | `fs/procfs/sysctl.rs`; defaults 0, 0, 2 and a fixed 2; a hardened distribution build compiles `dmesg_restrict=1` and `unprivileged_bpf_disabled=2` and raises `kptr_restrict` at boot, the Rux test images do neither |
| Address masking on every proc node | partial | `/proc/kallsyms` honors `kptr_restrict` (`debug/ksyms.rs`); `/proc/<pid>/stack` prints kernel text addresses without consulting it and has no open-time ptrace rule (`fs/procfs/pid.rs`) |
| Physical-memory and MSR device nodes, `/proc/kcore` | absent | `/dev/mem`, `/dev/kmem`, `/dev/port`, `/dev/cpu/*/msr`, `/dev/cpu/*/cpuid` do not exist |
| `userfaultfd`, `modify_ldt`, vsyscall | absent | the interfaces do not exist |
| io_uring | present | `io_uring/`; no disable knob |
| `perf_event_open` | present | `perf_event_paranoid=2` gate in `perf/mod.rs` |
| SysRq | present | mode 0200 only; all actions enabled by default |
| debugfs and tracefs | present | mounting needs `CAP_SYS_ADMIN` |

### 3.7 Debug and verification instruments

| Feature | Status | Evidence and limit |
|---|---|---|
| KASAN-class poisoning | partial | small_alloc poison under `slub_debug`; no redzones |
| KCSAN-class race checker | absent | — |
| lockdep | partial | compile-time lock keys (D-11); no runtime held-lock graph |
| KCOV and syscall fuzzing | absent | — |
| Kani, loom, SPIN, Miri, proptest | present | the project's own rig |
| unsafe ledger and `forbid(unsafe_code)` | present | `forbid-registry.txt`, `tcb-ledger.md` |
| IOMMU | absent | — |
| Confidential-computing guest support | n/a | not a target |

---

## 4. Corrections to the existing ledgers

These rows in the posture ledger and the gaps register described a state
that main had moved past. They were corrected on 2026-12-24 together
with this plan, and the site's hardening page with them. The table
stays as the record of what changed.

| Row said | Main today |
|---|---|
| SMAP/SMEP: not enabled | enabled on x86_64, boot-asserted |
| `/proc/kallsyms` shows real addresses; no `kptr_restrict` knob | the knob exists (`fs/procfs/sysctl.rs`, `debug/ksyms.rs`), default 0 |
| Capability enforcement: about 18 gate sites | about 100 sites covering 32 of 41 capabilities |
| Namespaces: PID and IPC real; net, user and mount are stubs | PID, UTS and mount are real; IPC and user are partial; net is a stub |
| eBPF-class runtime mitigation channel: absent | the eBPF base exists (`kernel/src/bpf`, privileged-only, tracing programs); the mitigation channel is still absent |
| seccomp: one filter, `TSYNC` / TRACE / NOTIF not applied, registered as an accepted divergence | unchanged; a `TSYNC` request that only filters the calling thread and a second filter that replaces the first give sandboxes less than they asked for, so the row is reclassified from accepted to project (§5 round 1, item 1.4) |
| attack surface: bpf returns ENOSYS, io_uring unaudited | bpf(2) is real and privileged-only; io_uring is real and has no disable knob |

---

## 5. The plan

Three rounds. Every item lands through the merge gate (AGENTS.md):
dual-arch build, riscv64 boot, the full suite, Tier 1; Tier 2 for
changes in fs, sched, mm and ipc; allocator and IRQ-path items carry the
written Tier 3 justification. Designs follow the reference kernel. An
item that leaves Rux with a different internal design records it in
`design-divergences.md`; every item updates the posture ledger
(`scripts/security_posture.py` ROWS) and gaps register §5 in the same
change. Each item names its acceptance test; where no LTP family covers
the behavior, the test is a probe in `userspace/probes/` and a unit row
in `kernel/src/tests/`.

### Round 1 — corrections

Controls that user space can already see (mount options, a sysctl, a
seccomp flag, a proc file) and that Rux does not apply. Each is a
contained change. They come first because a boundary that is reported
and not enforced is worse than one that is absent: software configures
it and relies on it.

| # | Item | Today | Target | Acceptance |
|---|---|---|---|---|
| 1.1 | Dumpable on a privilege change | exec keeps `dumpable=1` across a setuid exec; `ptrace_may_access` ignores it | A privilege change in exec or in the setuid family sets `dumpable` to 0; ptrace, `process_vm_readv` and the `/proc/<pid>` nodes that expose the address space refuse a non-dumpable target without `CAP_SYS_PTRACE` | probe: parent execs a setuid-root helper, attach and `environ` read fail; LTP ptrace family |
| 1.2 | Clear the set-id bits on write and truncate | only chown and fchown clear them | the first write and truncate through a file descriptor clear `S_ISUID` and `S_ISGID` and `security.capability` | LTP chmod / chown family plus a probe |
| 1.3 | Enforce `nosuid`, `noexec`, `nodev` | stored and reported only | `nosuid`: exec ignores the set-id bits; `noexec`: exec and executable `mmap` fail; `nodev`: opening a device node fails | probe on a tmpfs mounted with each flag |
| 1.4 | seccomp: `TSYNC` and stacking | one filter; `TSYNC` accepted and not applied; a new filter replaces the old | filters stack, the strictest action wins; `TSYNC` applies the filter to the whole thread group; `RET_TRAP` delivers SIGSYS with `si_callno`; `KILL_PROCESS` kills the group | unit rows plus a two-thread probe; the ledger row moves from accepted to ok |
| 1.5 | `mmap_min_addr` | 4 KiB, no sysctl, `MAP_FIXED` unchecked | 64 KiB default with the sysctl; enforced for `MAP_FIXED`, brk, stack growth, `shmat` and `mremap` | page-zero `MAP_FIXED` fails; LTP mmap family |
| 1.6 | `/proc/<pid>/stack` | prints kernel text addresses to any reader | masked under `kptr_restrict`; open needs the ptrace rule | probe with `kptr_restrict=1` as an unprivileged reader |
| 1.7 | `hidepid` | accepted, not enforced | levels 0, 1 and 2 enforced, or the option rejected until they are | probe |
| 1.8 | `CLONE_NEWCGROUP`, `CLONE_NEWTIME` | accepted and ignored | ENOSYS-level honesty: EINVAL until the namespaces exist | probe |
| 1.9 | `RLIMIT_NPROC` | check compiled out | isolate the null deref noted in `process/fork.rs`, enable the per-uid count | LTP rlimit family; fork-bomb probe under the limit |
| 1.10 | `SO_ATTACH_FILTER` | returns 0, installs nothing | the classic-BPF engine already used by seccomp runs the filter on receive; until then the call fails instead of succeeding | probe: a UDP socket with a filter drops matching datagrams |
| 1.11 | File capabilities on exec | xattr writable, never read | `security.capability` revision 2 is read on exec and intersected with the bounding set | LTP capget / execve family; probe with `setcap` |
| 1.12 | `AT_RANDOM` | time-seeded LCG | 16 bytes from the CRNG | unit row; two execs in the same tick differ |
| 1.13 | Supplementary groups in IPC checks | effective gid only | `in_group_p` semantics for SysV IPC and POSIX queues | LTP ipcrm / msgget family |
| 1.14 | Image sysctl policy | the test images leave `kptr_restrict` and `dmesg_restrict` at 0 | a sysctl.d in the test images raises both the way distributions do | boot shows the two sysctls |

### Round 2 — self-contained features

One lane each; the design is taken from the reference kernel. 2.1 comes
first because 2.2, 2.3, 2.5 and the random canary all need a seed.

| # | Item | Closes |
|---|---|---|
| 2.1 | Entropy and the CRNG: RDRAND / RDSEED on x86_64, virtio-rng, a seed from the boot loader or the device tree; entropy accounting; getrandom blocks until seeded | 3.2 kernel random numbers |
| 2.2 | User address randomization: mmap base, stack top, brk, PIE base, vDSO; `randomize_va_space` sysctl | 3.2 user ASLR |
| 2.3 | KASLR: the offset from the CRNG at entry; the boot log shows a value that changes per boot | 3.2 KASLR |
| 2.4 | Kernel text and rodata write protection after init, NX on data, a page-table tripwire | 3.2 kernel W^X |
| 2.5 | Compiler stack protector with a random canary; cost measured through the perf gate | 3.2 stack protector |
| 2.6 | KPTI and the indirect-branch mitigations on x86_64, with the reference's boot switches; cost measured | 3.2 KPTI, speculative execution |
| 2.7 | UMIP | 3.2 UMIP |
| 2.8 | Allocator hardening: encoded freelist pointers, redzones and a quarantine in the debug profile, page-allocator freelist randomization | 3.2 allocator hardening, KASAN-class poisoning |
| 2.9 | Hardened usercopy: a per-object region check at the uaccess capsules | 3.2 hardened usercopy |
| 2.10 | Typed refcount with decrement-to-zero as the only free path; overflow checks in release, cost measured | 3.2 refcount, arithmetic checks |
| 2.11 | Data-frame frees ordered behind completed shootdowns for `CLONE_VM` address spaces | 3.2 TLB shootdown ordering |
| 2.12 | Protected symlinks, hardlinks, fifos and regular files; `suid_dumpable`; pipe handlers for `core_pattern` | 3.1 protected links, core dump policy |
| 2.13 | Yama with `ptrace_scope`; `PR_SET_PTRACER`; `PR_SET_MDWE` | 3.1 Yama |
| 2.14 | Landlock | 3.1 Landlock |
| 2.15 | fanotify with permission events | 3.1 fanotify |
| 2.16 | Audit subsystem: netlink protocol, syscall rules, loginuid | 3.1 audit |
| 2.17 | Namespace-aware capability checks (`ns_capable`), full user namespaces, network namespaces, cgroup and time namespaces; the remaining rlimits | 3.3 namespaces, resource limits |
| 2.18 | Guard pages for the kernel stack on riscv64 and aarch64; PAN on aarch64 when the target implements it | 3.2 kernel stack guard, SMAP on aarch64 |
| 2.19 | A runtime lock graph in the debug profile | 3.7 lockdep |

### Round 3 — subsystems

Large pieces; each needs its own design note before a lane starts.

| # | Item | Closes |
|---|---|---|
| 3.1 | A mandatory access control policy engine on the existing LSM hooks. The OpenHarmony image's user space already speaks SELinux; `fs/selinuxfs.rs` is the starting point. BPF-LSM after the eBPF program types exist | 3.1 SELinux, LSM framework |
| 3.2 | netfilter with nftables, connection tracking and NAT; syncookies; the challenge ACK of RFC 5961; `rp_filter` | 3.5 netfilter, TCP resistance |
| 3.3 | The crypto API with `AF_ALG`, IPsec, kernel TLS, WireGuard | 3.5 crypto, IPsec, TLS |
| 3.4 | Integrity: IMA and EVM, fs-verity, device-mapper (verity, integrity, crypt), filesystem encryption, trusted and encrypted keys, a TPM driver, EFI boot with secure boot and lockdown | 3.4 all absent rows |
| 3.5 | IOMMU | 3.7 IOMMU |
| 3.6 | A KCSAN-class watchpoint checker in the debug profile | 3.7 KCSAN |
| 3.7 | eBPF: networking and LSM program types, a JIT, and the runtime mitigation channel (layer L6 of the security design) | 3.5 eBPF, L6 |
| 3.8 | KCOV and a syscall fuzzing loop | 3.7 KCOV |

### What stays as it is

The four surfaces from §2 stay closed until their reference safeguards
can ship with them: no runtime code loading (so no module signing to
get wrong), no kexec, no physical-memory or MSR device nodes, no
userfaultfd, no usermode helper. If one of them is ever added, its
signature check, capability gate or lockdown rule lands in the same
change.
