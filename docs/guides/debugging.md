# Debugging Guide

This guide covers the debugging infrastructure in Rux and how to diagnose kernel issues.

## Kernel Logging

### Log Levels

Rux uses Linux-compatible log levels (lower = higher priority):

| Level | Name     | Description              |
|-------|----------|--------------------------|
| 0     | emerg    | System is unusable       |
| 1     | alert    | Immediate action needed  |
| 2     | crit     | Critical conditions      |
| 3     | err      | Error conditions         |
| 4     | warn     | Warning conditions       |
| 5     | notice   | Normal but significant  |
| 6     | info     | Informational            |
| 7     | debug    | Debug-level messages     |

### Logging Macros

```rust
use crate::printk;

pr_emerg!("system unusable: {}", reason);   // Level 0
pr_err!("failed to allocate: {}", err);      // Level 3
pr_warn!("deprecated API called");           // Level 4
pr_info!("device initialized");              // Level 6
pr_debug!("value: {:#x}", val);             // Level 7 (debug builds only)
println!("boot: phase {} complete", n);      // Level 6 (alias for pr_info!)
```

### Console Output

Every console line carries the reference's record prefix — the timestamp
first, then the optional caller block:

```text
[    0.000000] arch: CR4.FSGSBASE enabled
[   16.747619] [kmsg] hello-from-kmsg
[   19.873279][    T1] [kmsg] hello-with-caller
```

- `[SSSSS.UUUUUU]` — seconds since boot (5 wide, grows past five digits)
  and microseconds (6 digits). On by default; `printk.time=0` on the
  command line (or `echo N >
  /sys/module/printk/parameters/time`) turns it off.
- `[    T1]` — the caller block (`printk.caller=1`, or
  `/sys/module/printk/parameters/caller`): the thread id of the task
  that printed, or `[    C0]` (the CPU number) from an interrupt
  context. Off by default, matching a reference build without
  CONFIG_PRINTK_CALLER; turning it on matches one with it.
- A record with several lines repeats the prefix on every line; a
  record whose text does not end in a newline still ends the line with
  one.

The timestamp and the caller block are adjacent — the single space
separating the prefix from the text comes after both.

During boot, all log levels are printed to the UART serial console.
The console log level follows the `loglevel=` / `quiet` command-line
parameters (the reference's semantics); to re-enable console output
from userspace:

```bash
# Show all messages (equivalent to the reference's dmesg -n 8)
dmesg -n 7
```

## kmsg Ring Buffer

All kernel messages are stored in a 1MB in-memory ring buffer, regardless of the console log level. This buffer is readable via:

- **`/dev/kmsg`** — the record-per-line device (`level,seq,timestamp,-;text`)
- **`/proc/kmsg`** — the blocking record-at-a-time stream (syslog(2)
  READ semantics: one record per read, shared consumption cursor,
  single reader; a second concurrent open answers EBUSY)
- **`syslog(2)` syscall** — action type 2 (read sequential) or 3 (read all)
- **`dmesg`** command — reads and displays the buffer

`syslog(2)` and `/proc/kmsg` hand out the syslog format
`<level>[SSSSS.UUUUUU] text`; the console shows the same lines without
the `<level>`. Each record stores the log level, the caller id, the
raw timestamp, a sequence number and up to 256 bytes of text. When the
buffer fills, oldest records are overwritten.

## Persistent Log (kmsg to Disk)

The klogd kernel thread archives the ring to `/var/log/kmsg` on the
ext4 root — enabled by default from `kernel/src/lib.rs` right after
the root mount. It is the console tail on disk: every line is stored
exactly as the console shows it, prefix included.

### Configuration

- **File path**: `/var/log/kmsg`
- **Maximum size**: 256 KiB (the write offset wraps; the inode size
  keeps the high-water mark, so after the first wrap the file is a
  torn window — old tail then new head)
- **Line format**: the console format (`[SSSSS.UUUUUU] text`, caller
  block when enabled)

### How It Works

1. `printk::persistent_log_init()` runs after the ext4 root is mounted
   and flushes the whole boot log once immediately.
2. The klogd thread wakes every 30 s and appends the ring delta (at
   most 512 records per flush). No kernel-side write happens on the
   print path itself.
3. Records live in the ring first; the file is the archive. A failed
   ext4 write leaves the delta in the ring for the next period (one
   warn line per failing flush).

### Reading the Log After a Crash

```bash
# Reboot and check the persistent log
cat /var/log/kmsg

# Show the last 50 lines
tail -50 /var/log/kmsg
```

The pstore record (`/sys/fs/pstore/console-ramoops-0`) complements
this file for the panic moment itself; `/var/log/kmsg` covers
steady state and power loss.

## Panic Handler

When the kernel panics, the panic handler outputs detailed diagnostic information directly to the UART serial port (bypassing the console log level). The system then halts with `wfi` instructions.

### Output Format

```
Kernel panic - not syncing:

PANIC: <panic message>
  Location: <file>:<line>

---[ end Kernel panic - not syncing ]---

Sstatus: 0000000000000000
Scause : 0000000000000000
Stval  : 0000000000000000
Sepc   : 0000000000000000

Registers:
  ra  : 0000000000000000  sp  : 0000000000000000  gp  : 0000000000000000  tp  : 0000000000000000
  t0  : 0000000000000000  t1  : 0000000000000000  t2  : 0000000000000000  s0  : 0000000000000000
  s1  : 0000000000000000  a0  : 0000000000000000  a1  : 0000000000000000  a2  : 0000000000000000
  a3  : 0000000000000000  a4  : 0000000000000000  a5  : 0000000000000000  a6  : 0000000000000000
  a7  : 0000000000000000  s2  : 0000000000000000  s3  : 0000000000000000  s4  : 0000000000000000
  s5  : 0000000000000000  s6  : 0000000000000000  s7  : 0000000000000000  s8  : 0000000000000000
  s9  : 0000000000000000  s10 : 0000000000000000  s11 : 0000000000000000  t3  : 0000000000000000
  t4  : 0000000000000000  t5  : 0000000000000000  t6  : 0000000000000000

Call trace:
  [<0xffffffff8005de36>] (current)
  [<0xffffffff801154b1>]
  [<0xffffffff80012345>]
```

### What Gets Printed

- **Panic message and source location** — the `panic!()` arguments and file:line
- **CSR registers** — `sstatus`, `scause`, `stval`, `sepc`
- **All 31 GPRs** — saved immediately via inline assembly before any stack unwinding
- **Stack backtrace** — walks the frame pointer chain (`s0/fp`), up to 32 frames

### Interpreting the Output

**Scause** (Supervisor Cause Register):
- Bit 63 set = interrupt, clear = exception
- Exception codes: 0 = instruction misaligned, 2 = illegal instruction, 8 = ecall from U-mode, 12 = instruction page fault, 13 = load page fault, 15 = store/AMO page fault
- Interrupt codes: 5 = supervisor timer, 9 = supervisor external

**Sepc** (Supervisor Exception Program Counter):
- The address of the instruction that caused the trap

**Stval** (Supervisor Trap Value):
- For page faults: the faulting virtual address
- For illegal instructions: the instruction bits

**Call trace**:
- The first address (`ra`) is the return address of the panicking function
- Subsequent addresses are caller return addresses, walking up the call stack
- Use `addr2line` or the kernel symbol table to resolve addresses to source locations

### Triggering a Panic for Testing

```rust
// In any kernel code path:
panic!("test panic for debugging");

// In a specific condition:
if some_condition {
    panic!("unexpected state: val={}", val);
}
```

## Debugging Workflow

### 1. Kernel Hangs (No Output)

If the kernel hangs with no visible output:

1. **Check persistent log** — reboot and `cat /var/log/kmsg` to see the last messages before the hang
2. **Enable console debug output** — change `printk::set_console_loglevel(0)` to `printk::set_console_loglevel(7)` in `main.rs` to see all messages on serial
3. **Add panic checkpoints** — insert `panic!("reached point X")` at various points to narrow down where the hang occurs

### 2. Page Fault in Kernel

If you see a kernel page fault:

1. Check `Stval` — the faulting address
2. Check `Sepc` — which instruction caused it
3. Check `Call trace` — the call chain leading to the fault
4. Common causes:
   - Null pointer dereference
   - Use-after-free
   - Accessing unmapped memory
   - Kernel stack overflow

### 3. Userspace Program Crashes

If a userspace program crashes:

1. Check `/proc/[pid]/maps` for the process's memory layout
2. Check `/var/log/kmsg` for kernel-side diagnostics (page faults, signals)
3. Look for `SIGSEGV` or `SIGKILL` signals in the log

### 4. Filesystem Issues

1. Check `/var/log/kmsg` for ext4 errors
2. Use `println!` (level 6) in the relevant code path — these are always logged to both ring buffer and persistent file
3. Verify the rootfs image integrity: `e2fsck -f test/rootfs.img`

## Build Modes

### Debug Build (default)

- `pr_debug!` macros are active
- Full panic output with register dump and stack trace
- Useful for active development

```bash
make build
```

### Release Build

- `pr_debug!` macros are compiled out (zero overhead)
- Panic handler still produces full diagnostic output
- Better optimization but harder to debug

```bash
make build RELEASE=1
```

## Source Files

| File | Description |
|------|-------------|
| `kernel/src/printk.rs` | printk ring buffer, log levels, persistent log |
| `kernel/src/main.rs` | panic handler, boot sequence |
| `kernel/src/console.rs` | UART serial driver |
| `kernel/src/arch/riscv64/trap.rs` | Trap/exception handling |
| `kernel/src/arch/riscv64/pt_regs.rs` | PtRegs structure (register layout) |

## Toggleable DFX Diagnostics

The kernel's observability facilities live in `kernel/src/dfx/` and come in
two flavors: **compile-time Cargo features** (hot-path hooks, zero overhead
when off) and **runtime boot-parameter switches** (`dfx=...`, enable
individually).

### Compile-time features (Cargo.toml)

| Feature | Cost | Purpose |
|---|---|---|
| `dfx-lock-owner` | One atomic store per lock/unlock | Spinlock holder tracking; deadlock warnings print `holder=<cpu>` |

```bash
# Regular build (zero DFX overhead)
cargo build --target riscv64gc-unknown-none-elf --features riscv64
# When hunting lock deadlocks
cargo build --target riscv64gc-unknown-none-elf --features riscv64,dfx-lock-owner
```

### Runtime switches (boot parameter `dfx=`, comma-separated)

| Switch | Purpose |
|---|---|
| `watchdog` | After a spinlock-deadlock warning, automatically print a full task-state snapshot (written directly via SBI, independent of printk) |
| `taskdump` | Reserved: on-demand task snapshot trigger hook |
| `memwatch` | Heap/page accounting per call-site (leak hunts) |
| `mmforensics` | mm forensic rings: PTE-install ledger, double-teardown detector, PT stamp rings — fork/exit hot-path cost, hunts only |
| `scribble` / `scribblepark` | Byte-level scribble hunter over task control words; park on first hit for gdb watchpoints |
| `schedtrace` / `steptrace` / `writetrace` / `syscalltrace` | Per-event traces (scheduler steps, instruction steps, write paths, syscall summaries) |
| `sysforensic` | Per-syscall forensic instruments (SYSCALL_RING double-record, per-task fail rings, comm-scan hooks) — off in production; p1_null paid 12 atomics/syscall before gating |
| `sysefault` | Names every syscall returning -EFAULT (rate-limited) |
| `sysring` | Alias for the SYSCALL_RING replay portion of `sysforensic` |
| `ohhunt` | OH graphics-hunt taps (drm ioctl/mmap/prime-import traces) |
| `wwcensus` | Wake-wait census heartbeats (perf-gate census boots) |

The full authoritative table is the switch registry in
`kernel/src/dfx/switches.rs` (`dfx_switch_table!`); `sysrq`/debugfs
control files mirror it under /sys/kernel/debug/dfx/.

```bash
-append "root=/dev/vda rw console=ttyS0 dfx=watchdog"
```

### Deadlock / hang capture tool

`test/hunt-wedge.sh` automatically builds a kernel with `dfx-lock-owner`,
then loops smoke + nettest + pipe-bomb workloads watching for two classes of
hangs (type A: lock-deadlock warning; type B: a pipe going silent with no
output for >30s). When either fires, it captures per-CPU registers / stacks /
disassembly through the QEMU monitor into `/tmp/rux-hunt/` and preserves that
round's `kernel.elf` for `addr2line` symbolization.

```bash
./test/hunt-wedge.sh [rounds]   # default 6; stops on capture, exit 0=caught, 2=not reproduced
```

Analyzing a capture: classify the hang from `hunt.log` (a DEADLOCK line vs.
pipe output stopping), symbolize `pc=`/`ra=` in `hunt.dump` with
`riscv64-linux-gnu-addr2line -e /tmp/rux-hunt/kernel.elf -f -C <addr>`, and
scan stack words for kernel `ra` values (symbolize the return-address list to
recover the call chain).
