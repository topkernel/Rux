//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
// The FRAMEWORK LIBRARY crate (crate-flip step: lib/bin split). This
// file was kernel/src/main.rs; the binary is now the thin composition
// shim (kernel/src/main.rs) that registers the service crate's entry
// and tail-calls rust_main_impl below.
#![no_std]
// The trace event table is declared through the `tracepoints!`
// token-muncher (kernel/src/trace/mod.rs): one recursion level per
// event, so the default 128 needs headroom for the growing table
// (148 events after dfx-migrate round 5).
#![recursion_limit = "4096"]
#![feature(lang_items, alloc_error_handler, linkage)]

extern crate log;
extern crate alloc;

use core::panic::PanicInfo;
use alloc::format;

pub mod arch;

/// Print an initialization progress line (the per-subsystem boot
/// report; the reference's pr_info probe lines are the model — e.g.
/// "virtio_blk virtio1: [vda] ..." — plain "module: fact", no status
/// column). Direct console write so the lines stay visible at
/// loglevel=4 like every other boot-progress line.
///
/// - `module`: subsystem prefix
/// - `desc`: the fact being reported (carries its own outcome)
pub fn print_status(module: &str, desc: &str, _success: bool) {
    print_status_ex(module, desc, None);
}

/// Same line; `success` = Some(false) appends "(failed)".
pub fn print_status_ex(module: &str, desc: &str, success: Option<bool>) {
    // Stage the whole line, then ONE batched console write
    // (perf-console). 512 bytes fit the full boot command line.
    fn push(line: &mut [u8; 512], n: &mut usize, bytes: &[u8]) {
        let room = line.len() - *n;
        let take = bytes.len().min(room);
        line[*n..*n + take].copy_from_slice(&bytes[..take]);
        *n += take;
    }
    let mut line = [0u8; 512];
    let mut n = 0usize;
    // The stamp LEADS the line (the reference's printk.time prefix shape:
    // "[    0.000000] module: text") — stamping after the text glued the
    // boot clock onto the line tail.
    let rt = crate::arch::cpu::read_time() as u64;
    let hz = crate::config::TIMER_CLOCK_FREQ_HZ as u64;
    let stamp = alloc::format!(
        "[{:5}.{:06}] ",
        (rt / hz) as u64,
        ((rt % hz) * 1_000_000 / hz) as u64
    );
    push(&mut line, &mut n, stamp.as_bytes());
    push(&mut line, &mut n, module.as_bytes());
    push(&mut line, &mut n, b": ");
    push(&mut line, &mut n, desc.as_bytes());
    if success == Some(false) {
        push(&mut line, &mut n, b" (failed)");
    }
    // Standard serial format: stamp the line IN PLACE with the boot
    // clock ([ SSSSS.UUUUUU], the printk.time shape) and keep the raw
    // console write. The printk_bytes detour was tried first and wedged
    // the boot right after the first four lines (12-11: the emit/guard
    // path has an early-context dependency the pre-printk boot does not
    // satisfy); the in-place stamp has no dependencies at all — read_time
    // works from the first instruction and the divisor is the boot freq
    // constant. Pre-calibration lines stamp [ 0.000000] like the
    // reference's early records.
    push(&mut line, &mut n, b"\n");
    crate::console::puts_bytes(&line[..n]);
}

#[cfg(feature = "riscv64")]
pub mod sbi;
pub mod mm;
pub mod safety;
pub mod console;
pub mod print;
pub mod printk;
pub mod drivers;
pub mod config;
pub mod list;
pub mod process;
pub mod sched;
pub mod fs;
pub mod signal;
pub mod security;
pub mod sync;
// Per-CPU access: the two legal forms (INV-PCPU-1). The subsystem's
// ONE audited unsafe file lives OUTSIDE the tree, declared here (the
// syscall/unsafe.rs sibling convention).
pub mod percpu;
#[path = "percpu/unsafe.rs"]
pub(crate) mod percpu_edges;
pub mod errno;
pub mod net;
pub mod cmdline;
pub mod init;
// The ROOT single files' ONE audited unsafe file (mainline minimal-first
// consolidation, 2026-11-27): boot_edges.rs git-mv'd to `unsafe.rs` on
// disk, module keeping its historical `boot_edges` identifier per the
// sibling convention (process/unsafe.rs -> `edges`, syscall/unsafe.rs ->
// `syscall_edges`) so every call site stays stable.
#[path = "unsafe.rs"]
pub mod boot_edges;
pub mod initrd;
pub mod syscall;
// The syscall tree is #![forbid(unsafe_code)] (the Layer-1 structural
// boundary); the subsystem's ONE audited unsafe file lives OUTSIDE the
// tree — declared here so the forbid does not apply to it. The FILE is
// `syscall/unsafe.rs` (2026-11-25 edges->unsafe.rs naming decision,
// git-mv'd to keep history); the module keeps its historical identifier
// so every `crate::syscall_edges` / `crate::syscall::edges` call site
// stays stable.
#[path = "syscall/unsafe.rs"]
pub(crate) mod syscall_edges;
pub mod interrupt;
pub mod debug;
pub mod ipc;
pub mod io_uring;
pub mod timer;
pub mod panic_policy;
pub mod trace;
pub mod perf;
pub mod bpf;
// The bpf tree is #![forbid(unsafe_code)]; the subsystem's ONE audited
// unsafe file lives OUTSIDE the tree, declared here (the syscall/
// lib.rs sibling convention). The FILE is `bpf/unsafe.rs` (the gate's
// per-subsystem name); the module id keeps the `edges` convention so
// call sites read like the other subsystems'.
#[path = "bpf/unsafe.rs"]
pub(crate) mod bpf_edges;
pub mod module;
#[cfg(feature = "cov-dump")]
pub mod cov;

#[cfg(feature = "unit-test")]
pub mod tests;

// Allocation error handler for no_std
//
// OOM defense (GNOME-oom postmortem): when the kernel heap is exhausted the
// panic path used to be the FIRST casualty — `panic!` formatting touches
// subsystems that want the very heap that just failed, and the machine died
// with an empty log. Before panicking, emit one allocation-free forensic
// line over the raw UART (SBI putchar, no locks, no fmt buffers): the
// failing layout size plus the return-address chain of the caller that
// asked for the memory, for offline addr2line. The chain lives entirely in
// live frames (this handler <- alloc::alloc::alloc <- __rust_alloc <- the
// kernel caller), so the validated walk in memwatch::walk_fp_chain cannot
// fault.
//
// ENOMEM defense (heap-v2): the handler used to end in an unconditional
// `panic!`, which stops every CPU — one process's OOM killed the whole
// machine. Linux answers a GFP_KERNEL allocation failure with SIGKILL/OOM
// for the offending task, not a kernel halt. `#[alloc_error_handler]` has
// signature `fn(Layout) -> !`, so "return null to the caller" is not
// literally possible here (fallible callers already see null from
// GlobalAlloc::alloc); what we CAN do is scope the damage: when the failure
// arrives on the retryable path — task (process) context, IRQs enabled (no
// lock_irqsave held), scheduler up — kill the CURRENT task with SIGKILL and
// let its teardown (which frees memory) run. Only IRQ/atomic-context
// failures, early-boot failures, or a second failure during the teardown
// itself still fall through to panic.
#[alloc_error_handler]
fn alloc_error_handler(layout: core::alloc::Layout) -> ! {
    use crate::debug::taskdump::{taskdump_dec, taskdump_raw_line};

    // Every failure prints its first line. The census below it (some
    // twenty lines through the raw console, interrupts off) prints for
    // the first eight failures and then once in five seconds: on a
    // fragmented heap the soak of 2026-12-27 had about one failure a
    // second, 6200 lines in three minutes.
    static FAILURES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    static CENSUS_AT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let failure = FAILURES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let census = {
        let now = crate::drivers::timer::get_jiffies();
        if failure < 8 || now.saturating_sub(CENSUS_AT.load(core::sync::atomic::Ordering::Relaxed)) >= 5 * crate::drivers::timer::HZ {
            CENSUS_AT.store(now, core::sync::atomic::Ordering::Relaxed);
            true
        } else {
            false
        }
    };
    taskdump_raw_line(b"\nALLOCTHROW #");
    taskdump_dec(failure as u64);
    taskdump_raw_line(b" size=");
    taskdump_dec(layout.size() as u64);
    taskdump_raw_line(b" align=");
    taskdump_dec(layout.align() as u64);
    if let Some(task) = crate::sched::current() {
        taskdump_raw_line(b" comm=");
        let comm = task.comm();
        let end = comm.iter().position(|&c| c == 0).unwrap_or(16);
        taskdump_raw_line(&comm[..end]);
        taskdump_raw_line(b" pid=");
        taskdump_dec(task.pid() as u64);
    }
    // Heap watermark at the failure moment (r14 family: is the 1GB heap
    // genuinely full, or did the free lists fragment/empty some other
    // way?). Lock-free census — see buddy_free_census_lockfree; taking
    // the allocator lock here could wedge the very print we die on.
    // Plus the page-cache total (warn_alloc's show_mem shape): the
    // cache is the one consumer that can lawfully hold gigabytes, so
    // "heap full" without the cache number names nothing. 2026-12-01
    // ubx11 face: heap 976MB free=0K — which consumer holds it?
    if census {
        let (heap_size, free_bytes, blocks) = crate::mm::buddy_free_census_lockfree();
        taskdump_raw_line(b"\nALLOCTHROW heap: size=");
        taskdump_dec((heap_size / 1024) as u64);
        taskdump_raw_line(b"K free=");
        taskdump_dec((free_bytes / 1024) as u64);
        taskdump_raw_line(b"K blocks[o0..]=");
        let max_o = blocks.len().min(8);
        for i in 0..max_o {
            taskdump_dec(blocks[i] as u64);
            taskdump_raw_line(b" ");
        }
        let cp = crate::fs::page_cache::page_cache_total_pages();
        taskdump_raw_line(b" cache_pages=");
        taskdump_dec(cp as u64);
        taskdump_raw_line(b" (");
        taskdump_dec((cp as u64 * 4096 / 1024) as u64);
        taskdump_raw_line(b"K)\n");
        // The blocks the page allocator gave the heap (mm/page_block.rs):
        // how many are live, their bytes, and how many were taken since
        // boot. A failure of a block layout with live=0 means the page
        // allocator had no such block either.
        taskdump_raw_line(b"ALLOCTHROW page_blocks: live=");
        taskdump_dec(crate::mm::page_block::LIVE.load(core::sync::atomic::Ordering::Relaxed) as u64);
        taskdump_raw_line(b" bytes=");
        taskdump_dec(crate::mm::page_block::LIVE_BYTES.load(core::sync::atomic::Ordering::Relaxed) as u64);
        taskdump_raw_line(b" taken=");
        taskdump_dec(crate::mm::page_block::TAKEN.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b"\n");
        // Kernel-heap reclaim before this failure (the direct reclaim
        // and kswapd's heap passes, mm/buddy_allocator.rs): whether
        // anything ran and what it freed. A failure with freed=0 and
        // passes=0 means the context could not reclaim; one with
        // failed>1 means the reclaimable caches were used up.
        taskdump_raw_line(b"ALLOCTHROW reclaim: passes=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_RECLAIM_PASSES.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" rounds=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_RECLAIM_ROUNDS.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" freed=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_RECLAIM_FREED.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" failed=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_RECLAIM_FAILED.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" wait_giveup=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_RECLAIM_GATE_GIVEUP.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" barren=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_RECLAIM_BARREN_ROUNDS.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" live_dentries=");
        taskdump_dec(crate::fs::dentry::dentry_live_count() as u64);
        taskdump_raw_line(b" cached_inodes=");
        taskdump_dec(crate::fs::inode::icache_live() as u64);
        taskdump_raw_line(b" drain_defers=");
        taskdump_dec(crate::fs::dentry::dentry_drain_defers());
        taskdump_raw_line(b" reclaim_list=");
        taskdump_dec(crate::fs::dentry::dentry_reclaim_list_len() as u64);
        taskdump_raw_line(b" wmark_checks=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_WMARK_CHECKS.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" wmark_wakes=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_WMARK_WAKES.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" balance_passes=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_BALANCE_PASSES.load(core::sync::atomic::Ordering::Relaxed));
        taskdump_raw_line(b" balance_rounds=");
        taskdump_dec(crate::mm::buddy_allocator::HEAP_BALANCE_ROUNDS.load(core::sync::atomic::Ordering::Relaxed));
        // The verdicts of every pass, in the order of ReclaimVerdict.
        // (the symbol table names them: run/nm on the kernel).
        let verdicts = crate::fs::dentry::dentry_reclaim_verdicts();
        for (i, v) in verdicts.iter().enumerate() {
            if *v == 0 {
                continue;
            }
            taskdump_raw_line(b" v");
            taskdump_dec(i as u64);
            taskdump_raw_line(b"=");
            taskdump_dec(*v);
        }
        taskdump_raw_line(b"\n");
    }
    // alloc-crash r12-16: the heap ledger at the exhaustion moment — the
    // live-per-call-site table is the evidence that names the consumer.
    // Pure atomics and raw UART (see dump_heap_ledger): no allocator lock,
    // no allocation, safe to print while the heap is dead full.
    if census {
    if crate::debug::memwatch::armed() {
        crate::debug::memwatch::dump_heap_ledger();
    }
    // The packing layer's own census (object counts vs pages) — this is
    // the line that proves the 852MB of 4KB-per-object waste is packed.
    crate::mm::small_alloc::census_line();
    // R75-followup: the validated walk (memwatch::walk_fp_chain) stops at the
    // first frame that fails its `next > fp` plausibility check, which in the
    // paint-agent capture yielded no usable frames. Dump the chain LENIENTLY
    // instead: every ra slot is printed raw and the symbolization happens
    // offline (addr2line over the built ELF; values outside kernel text are
    // simply ignored there). 16 frames cover syscall → vfs → driver → alloc.
    taskdump_raw_line(b" rawframes:");
    boot_edges::rawframes_line();
    taskdump_raw_line(b"\n");
    }

    // Scope the blast radius: process-context failures kill the offending
    // TASK (the kernel survives), everything else panics as before. The
    // TIF_MEMDIE latch is per-task (the same primitive mm/oom_kill.rs uses)
    // and prevents recursion: do_exit's own teardown (fd closes, mm drop,
    // printk) can allocate again and must land in panic, not back here.
    // SIGKILL (9) never triggers the coredump path inside do_exit, and the
    // flag dies with the task, so later failures on other tasks keep the
    // task-kill defense.
    let kill_self = crate::interrupt::preempt::in_task()
        && crate::arch::cpu::get_interrupts_state()
        && match crate::sched::current() {
            Some(task) => {
                use crate::process::task::TIF_MEMDIE;
                if task.test_ti_flag(TIF_MEMDIE) {
                    false
                } else {
                    task.set_ti_flag(TIF_MEMDIE);
                    true
                }
            }
            None => false,
        };
    if kill_self {
        taskdump_raw_line(b"ALLOCTHROW -> SIGKILL current task (task-context ENOMEM)\n");
        crate::process::exit::do_exit(-9);
    }
    panic!("Allocation error: {:?}", layout);
}


/// The post-heap half of rust_main. x86_64 enters it on the fresh 4MB
/// kernel stack via boot_stack_continuation; riscv64 calls it directly
/// (its whole boot fits the .boot stack).
pub fn rust_main_tail() -> ! {
    // RUX-RISCV-LAYOUT guard (see the KERNEL_RESERVE_SIZE comment): halt
    // loudly if the kernel image (text+data+bss incl. the boot stack) has
    // again grown past the heap's physical base. Without this the overlap
    // is silent: kernel statics and the first heap pages scribble each
    // other and the failure surfaces far away as random queue/dentry/
    // BTreeMap corruption.
    #[cfg(feature = "riscv64")]
    {
        let image_end_va = boot_edges::image_end_va();
        let image_end_phys = image_end_va - 0xffff_ffff_8000_0000 + 0x8020_0000;
        if image_end_phys > KERNEL_HEAP_PHYS {
            use crate::console::putchar;
            const MSG: &[u8] = b"\nFATAL: kernel image end 0x";
            for &b in MSG { putchar(b); }
            let mut v = image_end_phys as u64;
            let mut buf = [0u8; 16];
            let mut n = 0;
            while v > 0 && n < 16 {
                let d = (v & 0xF) as u8;
                buf[n] = if d < 10 { b'0' + d } else { b'a' + d - 10 };
                v >>= 4; n += 1;
            }
            for i in (0..n).rev() { putchar(buf[i]); }
            const MSG2: &[u8] = b" overlaps heap base - enlarge KERNEL_RESERVE_SIZE/KERNEL_HEAP_PHYS\n";
            for &b in MSG2 { putchar(b); }
            loop { crate::arch::cpu::wfi(); }
        }
    }

    // Initialize Slab allocator (use virtual address in linear mapping region).
    // RAM-clamped static regions (see the early boot block): slab follows the
    // EFFECTIVE heap end and is skipped entirely when the machine had no room.
    let heap_size_eff = HEAP_SIZE_EFF.load(core::sync::atomic::Ordering::Acquire);
    // The effective base: the compile-time window, or the small-RAM
    // relocation target (see the early boot block). The slab follows the
    // EFFECTIVE heap end.
    let heap_base_eff = HEAP_BASE_EFF.load(core::sync::atomic::Ordering::Acquire);
    let slab_phys = heap_base_eff + heap_size_eff;
    let slab_end_eff = HEAP_SLAB_END_EFF.load(core::sync::atomic::Ordering::Acquire);
    let slab_size_eff = slab_end_eff.saturating_sub(slab_phys);
    if slab_size_eff > 0 {
        let slab_start = slab_phys + arch::mm::VA_PA_OFFSET;
        mm::init_slab(slab_start, slab_size_eff);
    }

    // ========== Heap initialized, format! can be used below ==========

    print_status("console", "16550 UART driver", true);

    // Initialize SMP multi-core support info
    {
        let cpu_count = arch::smp::num_started_cpus();
        if cpu_count > 1 {
            print_status("smp", &format!("{} CPU(s) online", cpu_count), true);
        }
    }

    print_status("mm", "buddy allocator order 0-12", true);

    // Display the EFFECTIVE heap window (the config cap, or the clamped/
    // relocated window the allocator actually seeded — identical to the
    // config on machines with room).
    let heap_info = format!(
        "heap region {}MB @ {:#x}",
        heap_size_eff / (1024 * 1024),
        heap_base_eff
    );
    print_status("mm", &heap_info, true);
    print_status("mm", "slab allocator 4MB", true);

    // Initialize command line argument parsing (needs to be after heap initialization)
    {
        #[cfg(feature = "riscv64")]
        {
            let dtb_ptr = arch::boot::get_dtb_pointer();
            cmdline::init(dtb_ptr);
            print_status("boot", "FDT/DTB parsed", true);
        }
        #[cfg(feature = "x86_64")]
        {
            cmdline::init_from(arch::boot::boot_cmdline());
            print_status("boot", "multiboot cmdline + e820 parsed", true);
            // MPK evaluation probe (Layer 3, unsafe-5000-plan.md):
            // enable_debug_mpkprobe, BSP-only, default off — capability
            // check + WRPKRU cost + the fault-injection prototype (the
            // mpkprobe=1 boot flag is gone; user directive 2026-12-01).
            // Runs here (post-mm): the probe needs the static-root walk.
            if crate::config::DEBUG_MPKPROBE {
                arch::x86_64::mpk::probe();
            }
            // MPK phase 1 (the standing guard): arm BEFORE the PCI
            // probe so the vrings created there can tag their avail
            // sections. enable_debug_mpkguard, default off; a no-op
            // without the hardware bit. Reference-shaped as CONFIG-class
            // security hardening: a build selects the behavior.
            if crate::config::DEBUG_MPKGUARD {
                if arch::mpk::guard_arm() {
                    // The standing-backstop self-test (phase 1's
                    // negative probe): a dedicated page-aligned block,
                    // its first page pkey-tagged, a raw write with the
                    // zone CLOSED must #PF through the ex_table window.
                    if let Some(mut b) =
                        crate::safety::dma::DmaBlock::new(8192, 4096)
                    {
                        let pages = b.set_pkey_range(0, 4096);
                        if pages == 1 {
                            if let Some(t) = b.pkey_target() {
                                arch::x86_64::mpk::probe_guard_escape(t);
                            }
                        } else {
                            println!("mpkguard: self-test tag failed ({})", pages);
                        }
                        // UNTAG then drop: the freed page must re-enter
                        // the allocator pkey-0 (a still-tagged freed
                        // page faults every later user — the garbled
                        // first boot's lesson).
                        b.clear_pkey_range();
                        drop(b);
                    }
                }
            }
        }
        // aarch64: QEMU's ELF -kernel boot passes no cmdline (the -append
        // protocol is Linux-image-only, like the missing DTB pointer) —
        // parse the embedded DTB's /chosen if present, else the default
        // (root=/dev/vda rw console=ttyS0 init=/sbin/init) applies.
        #[cfg(feature = "aarch64")]
        {
            let dtb_ptr = arch::boot::get_dtb_pointer();
            cmdline::init(dtb_ptr);
            print_status("boot", "DTB cmdline (embedded blob)", true);
        }
        if let Some(cmdline) = cmdline::get_cmdline() {
            if !cmdline.is_empty() {
                print_status("boot", &format!("command line: {}", cmdline), true);
            }
        }

        // OH Phase 1: console= names the primary console device (the last
        // console= token, options stripped). riscv64 virt has exactly one
        // serial device (ns16550a = ttyS0), which is what the printk
        // console and /dev/console use; a cmdline naming anything else is
        // reported as unavailable rather than silently ignored.
        {
            let primary = cmdline::get_console_device();
            if primary == "ttyS0" {
                print_status("console", "console=ttyS0", true);
            } else {
                print_status(
                    "console",
                    &format!("console={} unavailable, keeping ttyS0", primary),
                    false,
                );
            }
        }
    }

    // Boot hart continues with remaining init (only hart reaches here)
    {
        // =====================================================================
        // paging_init - remaining phases
        // =====================================================================
        // Note: memblock_init, memory region parsing, memblock_reserve,
        // and setup_linear_mapping were already done above (before heap init).
        {
            // Re-read memory regions (riscv64 re-parses the FDT via the
            // linear mapping; the x86_64 multiboot copy in BSS is always
            // valid, so just rebuild the list)
            #[cfg(feature = "riscv64")]
            let memory_regions = {
                let dtb_phys = arch::boot::get_dtb_pointer();
                let dtb_virt = arch::mm::phys_to_virt(
                    arch::mm::PhysAddr::new(dtb_phys)
                ).bits();
                cmdline::parse_memory_regions(dtb_virt)
            };
            // aarch64: dtb_pointer holds the embedded blob's LINKED VA —
            // walk it directly; phys_to_virt would mistranslate.
            #[cfg(feature = "aarch64")]
            let memory_regions = {
                let dtb_virt = arch::boot::get_dtb_pointer();
                cmdline::parse_memory_regions(dtb_virt)
            };
            #[cfg(feature = "x86_64")]
            let memory_regions = x86_boot_memory_regions();

            // Calculate total physical memory
            let total_phys_memory: usize = memory_regions.iter().map(|r| r.size).sum();

            print_status("mm", &format!("linear mapping {} MB",
                total_phys_memory / (1024 * 1024)), true);

            // PFN-space sizing (fake-OOM family, the "phantom drift"
            // mechanism): descriptors/vmemmap/zone are indexed LINEARLY
            // from MEMORY_PHYS_BASE, so the descriptor count must cover
            // the HIGHEST PFN of the discovered map — not the SUM of
            // region sizes. On q35 -m 4G the e820 map is 2 GiB below 4G
            // plus 2 GiB above 4G: sizing by the sum (4095 MB) left every
            // above-4G page outside the descriptor array (2 GiB of RAM
            // invisible: unallocatable, and freed above-4G pages dropped
            // as "WILD"), while the 3 GiB..4 GiB MMIO hole got phantom
            // rc==0 descriptors that the MEMLEDGER census counted as
            // free-page drift (b126: drift=744314 with zero runtime
            // leaks — the entire number was phantom hole descriptors plus
            // structurally unmanaged low memory).
            let max_phys_end: usize = memory_regions
                .iter()
                .map(|r| r.base + r.size)
                .max()
                .unwrap_or(0);
            let start_pfn = MEMORY_PHYS_BASE / mm::PAGE_SIZE;
            let nr_pages = (max_phys_end / mm::PAGE_SIZE).saturating_sub(start_pfn);
            let span_size = max_phys_end.saturating_sub(MEMORY_PHYS_BASE);
            // Usable RAM (sum, holes excluded) — the honest MemTotal.
            mm::page_desc::set_present_pages(total_phys_memory / mm::PAGE_SIZE);

            // Initialize vmemmap mapping
            // (nr_pages now covers the full PFN span including holes)

            if mm::vmemmap::init_vmemmap(start_pfn, nr_pages).is_ok() {
                print_status("mm", "vmemmap mapping initialized", true);
            } else {
                print_status("mm", "vmemmap mapping failed", false);
            }

            // Initialize kernel memory layout. phys_size is the PFN SPAN
            // (max region end − base), NOT the sum of usable regions: the
            // zone/descriptors/vmemmap are span-based now, and layout's
            // phys_end feeds create_user_address_space's allocation
            // validation — a sum-based bound (holes excluded) rejected
            // the top-of-RAM pages the zone hands out first and every
            // exec died with ENOMEM (the r4/r5 bisect).
            // The effective heap base (compile-time window, or the
            // small-RAM relocation target — see the early boot block);
            // layout must derive the SAME carve the allocator seeded.
            let heap_base_eff = HEAP_BASE_EFF.load(core::sync::atomic::Ordering::Acquire);
            let layout = mm::layout::KernelMemoryLayout::init_from_memblock(
                MEMORY_PHYS_BASE,
                span_size,
                KERNEL_PHYS_LOAD_ADDR,
                heap_base_eff,
                // Contiguous-usable clamp for the heap+slab carve (holes
                // are unmapped in the linear map — rs-egl r12/13/15);
                // phys_size above stays the full PFN span on purpose.
                mm::layout::heap_region_end(&memory_regions, heap_base_eff),
            );
            mm::layout::kernel_layout_init(layout);
            // Boot-time cross-check: heap/slab ranges must be reserved in
            // memblock and inside physical memory (review 4.20).
            mm::layout::assert_memblock_consistency(&layout);
            print_status("mm", &format!("layout: kernel={:#x}-{:#x}",
                layout.kernel_start, layout.kernel_end), true);
            print_status("mm", &format!("layout: heap={:#x}-{:#x}",
                layout.heap_start, layout.heap_start + layout.heap_size), true);

            // Initialize page descriptors
            mm::page::init_page_descriptors(start_pfn, nr_pages);
            // Mark NON-RAM PFNs (MMIO holes, firmware gaps) Reserved so no
            // descriptor in the span can be mistaken for a free page (the
            // phantom-drift mechanism above).
            mm::page_desc::mark_non_ram_pages(&memory_regions);
            print_status("mm", &format!("{} page descriptors (span {} MB, present {} MB)",
                nr_pages, span_size / (1024 * 1024), total_phys_memory / (1024 * 1024)), true);

            // Initialize zone allocator over the FULL discovered PFN span
            // (holes stay unseeded + Reserved; the above-4G regions become
            // allocatable; memory below the heap/slab statics is seeded
            // too — the old kernel_end-clamped span left ~980 MB
            // unmanaged on x86_64).
            mm::init_zone_system(MEMORY_PHYS_BASE, span_size, 0);
            // Managed-RAM banner (fake-OOM family): the zone span actually
            // handed to the buddy, so a truncation (config-vs-machine size
            // mismatch) is visible on the serial log at boot.
            let managed = mm::page_desc::nr_descs() * mm::PAGE_SIZE;
            print_status("mm", &alloc::format!(
                "zone allocator initialized ({} descriptors, {} MB managed)",
                mm::page_desc::nr_descs(), managed / (1024 * 1024)), true);

            // Switch to late stage (use buddy allocator for page tables)
            arch::mm::pt_ops_set_late();

            // Print memblock summary
            let total_mb = mm::memblock_total_memory() / (1024 * 1024);
            let avail_mb = mm::memblock_available_memory() / (1024 * 1024);
            print_status("memblock", &format!("total {}MB, available {}MB", total_mb, avail_mb), true);
        }

        // Setup device mappings (PLIC, VirtIO, CLINT, etc.)
        arch::mm::setup_device_mappings();
        print_status("mm", "device mappings created", true);

        // Task kernel stacks with guard pages (the reference's
        // CONFIG_VMAP_STACK shape; mm/vmap_stack.rs, x86_64; no-op
        // elsewhere). MUST run before the first fork: the arena's PML4
        // slot installed here is shared into every address space copied
        // after it, so guarded stacks are reachable under every CR3.
        mm::vmap_stack::init_arena();

        // x86_64: bring up the HPET clocksource before any timekeeper
        // consumer (RTC epoch read below, vDSO page, printk stamps) so
        // the whole boot runs on the exact virtual-clock timebase.
        // Without an HPET the calibrated-TSC timebase applies (hpet.rs).
        #[cfg(feature = "x86_64")]
        {
            let ok = drivers::timer::hpet::init();
            // sc109: the launcher's vDSO-less clock_gettime path paid an
            // HPET MMIO VM exit per call and burned its whole 3 s appspawn
            // watchdog (stime focus histogram: hpet driver page). The
            // TSC timekeeper removes that. sc114 verified: 0 u32-us
            // wraps, 0 watchdog kills, and the FIRST EVER successful
            // launcher spawns (3x result:0). sc110-114's "~25 s step"
            // was the shift-12 ceil rounding running the mapping 4.796%
            // fast (crossing the 25 s resync threshold at uptime
            // 522.17 s, deterministic) — fixed by TSC_MULSHIFT=32 +
            // nearest rounding. DEFAULT ON; `tscclk=0` opts back into
            // the pure-HPET clocksource for A/B.
            let tsc_clk = ok
                && crate::cmdline::get_param("tscclk")
                    .map(|v| v != "0")
                    .unwrap_or(true)
                && drivers::timer::hpet::calibrate_tsc();
            print_status(
                "timer",
                if ok {
                    if tsc_clk {
                        "HPET-calibrated TSC timekeeper (no MMIO per read)"
                    } else {
                        "HPET clocksource (virtual-clock exact)"
                    }
                } else {
                    "HPET absent — calibrated-TSC timebase"
                },
                ok,
            );
        }

        // Arm the wall clock from the platform's RTC — the CMOS RTC on
        // x86_64, the goldfish RTC of QEMU's virt machine elsewhere: one
        // boot-time read derives the REALTIME epoch offset used by
        // clock_gettime/gettimeofday, the vDSO fast path and filesystem
        // timestamps. Must precede vdso_init() (which snapshots the
        // offset) and any file creation; if the RTC is unreadable the
        // offset stays 0 and the system runs on monotonic boot time.
        drivers::rtc::rtc_init_wall_clock();

        // Initialize IRQ framework
        {
            interrupt::init();
            print_status("irq", "irq_desc array initialized", true);
        }

        // Initialize interrupt controller (PLIC on riscv64; the 8259 PIC
        // on x86_64 is programmed by the arch trap bring-up)
        {
            drivers::intc::init();
            #[cfg(feature = "riscv64")]
            print_status("intc", "PLIC @ 0x0C000000", true);
            #[cfg(feature = "riscv64")]
            print_status("intc", "IRQ domain + chip registered", true);
        }

        // Initialize IPI (inter-processor interrupt)
        {
            arch::ipi::init();
            #[cfg(feature = "riscv64")]
            print_status("ipi", "SSIP software IRQ + bitmap multiplexing", true);
        }

        // Initialize UART interrupt-driven RX (after PLIC)
        {
            console::init_irq();
            print_status("console", "UART interrupt-driven RX", true);
        }

        // Initialize file system
        {
            // Initialize block I/O layer
            fs::bio::init();
            print_status("bio", "buffer cache layer", true);

            // Initialize ext4 file system
            fs::ext4::init();
            print_status("fs", "ext4 driver loaded", true);

            // Initialize RootFS
            let rootfs_result = fs::rootfs::init_rootfs();
            print_status("fs", "ramfs mounted /", rootfs_result.is_ok());
            if rootfs_result.is_ok() {
                // Build dentry tree for rootfs
                fs::vfs::vfs_mount("/", fs::rootfs::create_root_inode(),
                    fs::mount::MntFlags::new(0));

                // OH Phase 1 prereq: unpack the boot initrd (gzip cpio
                // newc) into the ramfs root. root=/dev/ram0 boots run
                // entirely from this content; root=/dev/vdX boots with an
                // initrd follow the Linux initramfs model (the archive's
                // /init runs first and is responsible for switch_root).
                match initrd::load() {
                    Ok(stats) => {
                        print_status("initrd", &format!(
                            "{} files, {} dirs, {} links, {}KB, {} special skipped",
                            stats.files, stats.dirs,
                            stats.symlinks + stats.hardlinks,
                            stats.total_bytes / 1024,
                            stats.skipped_special), true);
                    }
                    Err("no initrd image") => {
                        // Normal for -kernel-only boots; nothing to report.
                    }
                    Err(e) => print_status("initrd", &format!("unpack failed: {}", e), false),
                }
            }

            // Initialize ProcFS and mount to /proc (if configured to enable)
            if crate::config::AUTO_MOUNT_PROCFS {
                let procfs_result = fs::procfs::init_procfs();
                print_status("fs", "procfs initialized", procfs_result.is_ok());
                if procfs_result.is_ok() {
                    let mount_result = fs::procfs::mount_procfs();
                    print_status("fs", "procfs mounted /proc", mount_result.is_ok());
                    if mount_result.is_ok() {
                        if let Some(sb) = fs::procfs::get_procfs_sb() {
                            // Build dentry tree for procfs
                            fs::vfs::vfs_mount("/proc", fs::procfs::create_root_inode(),
                                fs::mount::MntFlags::new(0));
                        }
                    }
                }
            }

            // Auto-mount sysfs at /sys (same rationale as procfs above):
            // stock userland — Xorg's fbdevhw fbdev_open() readlinks
            // /sys/class/graphics/fb0 and silently refuses /dev/fb0 when
            // the lookup fails; udev's DEVPATH walks need it too. runit
            // and other minimal inits never mount it themselves.
            {
                let sysfs_init = fs::sysfs::init_sysfs();
                let sysfs_mount = sysfs_init.and_then(|_| fs::sysfs::mount_sysfs());
                let ok = sysfs_mount
                    .map(|_| {
                        fs::vfs::vfs_mount(
                            "/sys",
                            fs::sysfs::create_root_inode(),
                            fs::mount::MntFlags::new(0),
                        );
                        fs::mount::register_mount("sysfs", "/sys", "sysfs", "rw");
                    })
                    .is_ok();
                print_status("fs", "sysfs mounted /sys", ok);
            }

            // debugfs at /sys/kernel/debug (Linux layout). debugfs is
            // where the kernel exposes debug knobs that are deliberately
            // not part of the stable userspace ABI — Rux uses it for the
            // DFX instrument switches (see debug/mod.rs).
            {
                let debugfs_init = fs::debugfs::init_debugfs();
                let debugfs_mount = debugfs_init.and_then(|_| fs::debugfs::mount_debugfs());
                let ok = debugfs_mount
                    .map(|_| {
                        // The mount point must already exist in the dentry
                        // tree WITH an inode: vfs_mount walks the path and
                        // creates missing components as bare dentries,
                        // which would shadow sysfs's /sys/kernel
                        // directory (uevent, uevent_seqnum). Resolving
                        // the path first populates the chain properly.
                        let _ = fs::vfs::path_lookup("/sys/kernel/debug", 0);
                        fs::vfs::vfs_mount(
                            "/sys/kernel/debug",
                            fs::debugfs::create_root_inode(),
                            fs::mount::MntFlags::new(0),
                        );
                        fs::mount::register_mount(
                            "debugfs",
                            "/sys/kernel/debug",
                            "debugfs",
                            "rw",
                        );
                    })
                    .is_ok();
                print_status("fs", "debugfs mounted /sys/kernel/debug", ok);
            }

            // tracefs at /sys/kernel/tracing (the reference's canonical
            // tracefs location). One instance, two paths: the same
            // superblock is also mounted at /sys/kernel/debug/tracing,
            // the way the reference automounts tracefs under debugfs —
            // consumers of either path see the same files.
            // (launcher-errno lane) The alias mountpoint must exist IN
            // THE DEBUGFS TREE first: vfs_mount can attach a mount to a
            // bare dcache-only child, but path_lookup resolves through
            // the debugfs INODE ops, which answered ENOENT for a
            // "tracing" child that exists only in the dcache — every
            // /sys/kernel/debug/tracing chmod then failed ENOENT (a
            // 259-row ours-only error family vs the reference, whose
            // kernel automounts tracefs under its debugfs).
            {
                fs::debugfs::create_dir("tracing");
                let ok = fs::tracefs::init_tracefs()
                    .and_then(|_| fs::tracefs::mount_at("/sys/kernel/tracing"))
                    .and_then(|_| fs::tracefs::mount_at("/sys/kernel/debug/tracing"))
                    .is_ok();
                print_status("fs", "tracefs mounted /sys/kernel/tracing", ok);
            }

            // cgroup v2 unified hierarchy (U1b). init ALWAYS registers
            // the filesystem type (`mount -t cgroup2` from userspace —
            // what real systemd does for itself). The BOOT pre-mount is
            // OPT-IN via `cgroup2pre` (gdm bring-up r17b): reference
            // kernels never mount cgroupfs — a kernel-pre-mounted
            // /sys/fs/cgroup whose root node lists EVERY task, plus an
            // always-populated /proc/[pid]/cgroup, made udevd (spawned
            // by pid 1 with sd_booted()>0) record the ROOT cgroup as
            // its own; its on_post() idle cleanup then cg_kill()ed the
            // entire daemon set. With the pre-mount off and no
            // userspace mount, /proc/self/cgroup reads empty and
            // cg_pid_get_path() answers -ENOMEDIUM — udevd records no
            // cgroup and never sweeps.
            {
                let cg_init = fs::cgroup::init_cgroupfs();
                print_status("cgroup", "v2 unified hierarchy init", cg_init.is_ok());
                if cg_init.is_ok() && crate::cmdline::has_param("cgroup2pre") {
                    // The mount point chain must already exist in the
                    // dentry tree WITH inodes (the debugfs precedent
                    // above): vfs_mount walks the path and creates
                    // missing components as bare dentries, and the bare
                    // "fs" dentry under the sysfs mount shadowed the
                    // sysfs /sys/fs kobject — every /sys/fs/* lookup
                    // answered ENOENT afterwards (readdir still listed
                    // the children: readdir reads the inode, lookup the
                    // dentry). Resolving the path first populates the
                    // chain through sysfs_lookup.
                    let _ = fs::vfs::path_lookup("/sys/fs/cgroup", 0);
                    let cg_mount = fs::cgroup::mount_cgroupfs("/sys/fs/cgroup");
                    print_status("cgroup", "cgroup2 mounted /sys/fs/cgroup", cg_mount.is_ok());
                }
            }
        }

        // Initialize block devices (for rootfs)
        {
            // First scan MMIO devices (virtio-blk-device)
            let mmio_count = drivers::probe::init_block_devices();
            if mmio_count > 0 {
                print_status("driver", &format!("virtio-blk MMIO x{}", mmio_count), true);
            }
            // Then scan PCI devices (virtio-blk-pci)
            let pci_count = drivers::probe::init_pci_block_devices();
            if pci_count > 0 {
                print_status("driver", &format!("virtio-blk PCI x{}", pci_count), true);
                print_status("driver", "GenDisk registered", true);
            }

            // OH Phase 1 prereq: the kernel command line drives the root
            // filesystem choice (root=/dev/ram0 | /dev/vda | ...). The old
            // behavior (auto-mount the first ext4 found) survives as the
            // fallback for unparsed root= values.
            mount_root_filesystem();
        }

        // Initialize swap on the root block device (tail carve).
        //
        // Boot-order constraints (P1 swap wiring, 2026-09):
        //  - AFTER bio::init() and the block-device probes above (the
        //    activation path reads the swap header and ext4 superblock
        //    via blkdev_read — the same sync-poll I/O the ext4 mount
        //    above already uses, proven safe with SEIE still off);
        //  - AFTER the zone allocator (mm::init_zone_system, earlier):
        //    swap only matters once pages can be allocated/reclaimed;
        //  - BEFORE kswapd::init() below, so no reclaim path can observe
        //    the subsystem half-initialized, and before init (PID 1).
        // Note: the plan originally said "before rootfs mount", but block
        // devices only appear after the rootfs/ext4 mount in this boot
        // sequence, so this is the earliest safe point.
        // swap_init refuses to enable when the tail carve would overlap
        // the ext4 filesystem (see the ext4 guard in mm/swap.rs).
        {
            mm::swap::swap_init();
            print_status_ex(
                "mm",
                &format!("swap {} MB tail carve", crate::config::SWAP_SIZE_MB),
                if mm::swap::nr_active_swap() { Some(true) } else { None },
            );
        }

        // Initialize network devices
        {
            let device_count = drivers::probe::init_network_devices();
            if device_count > 0 {
                print_status("driver", &format!("virtio-net x{}", device_count), true);
            }
            // TCP manager, timer and routing table must be live before any
            // packet can arrive: RX/softirq paths dereference them
            // unconditionally, and the timer softirq ticks from the first
            // clock interrupt (review NET NEW-C4 — init was never called).
            crate::net::tcp::init_tcp_manager();
            crate::net::tcp_timer::init_tcp_timer_manager();
            crate::net::ipv4::route::route_init();
            // P2 vDSO: build the vDSO ELF page and prime the time-data
            // page — must run before the first execve maps it.
            crate::mm::vdso::vdso_init();
            // 106th: on x86_64 the mapping is LIVE (real x86-64 code
            // page + AT_SYSINFO_EHDR in every auxv — the 21.3M-calls/
            // boot clock_gettime lever). riscv64/aarch64 keep the page
            // built with mapping off (statics outside the linear map).
            #[cfg(feature = "x86_64")]
            print_status_ex("vdso", "page built; mapping ON (x86_64)", None);
            #[cfg(not(feature = "x86_64"))]
            print_status_ex("vdso", "page built; mapping off", None);
            // P2 boot ip=a.b.c.d: override the hardcoded slirp default
            // (10.0.2.15) with the address given on the kernel command
            // line — replaces hardcoding for non-default QEMU networks.
            if let Some(ip_str) = cmdline::get_param("ip") {
                if let Some(ip) = cmdline::parse_ipv4_addr(&ip_str) {
                    crate::net::arp::set_local_ip(ip);
                    let a = (ip >> 24) & 0xFF;
                    let b = (ip >> 16) & 0xFF;
                    let c = (ip >> 8) & 0xFF;
                    let d = ip & 0xFF;
                    print_status(
                        "net",
                        &format!("boot ip={}.{}.{}.{}", a, b, c, d),
                        true,
                    );
                } else {
                }
            }
            // P1 IPv6: SLAAC link-local (fe80::/64 + EUI-64) + Router
            // Solicitation. No NIC is fine — the stack simply stays v4-only.
            crate::net::ipv6::ipv6_init();
        }

        // Initialize security subsystem (before scheduler / process creation)
        security::security_init();

        // Initialize process scheduler
        {
            crate::process::pid_hash::init();
            sched::init();
            print_status("sched", "CFS scheduler v1", true);
            print_status("sched", "runqueue per-CPU", true);
            print_status("sched", "PID allocator init", true);
            print_status("sched", "idle task (PID 0)", true);

            // (PCP per-CPU pages init removed together with mm/pcp.rs —
            // the module had zero live consumers; see mm/mod.rs note.)
        }

        // Initialize kswapd background reclaim thread
        {
            mm::kswapd::init();
            print_status("mm", "kswapd reclaim thread", true);
        }

        // Initialize DFX subsystem (must be after sched::init)
        {
            debug::init();
            print_status("dfx", "diagnostic subsystem", true);
        }

        // The reference's trace_event= boot parameter: comma-separated
        // set_event tokens applied before the first userspace
        // instruction (kernel/trace/trace_events.c __setup).
        {
            trace::files::init_from_cmdline();
        }

        // __setup("nohz_full=") — the full-dynticks CPU list
        // (kernel/time/tick-sched.c tick_nohz_full_setup); parsed from
        // the arch-neutral cmdline store (multiboot/DTB /chosen).
        if let Some(arg) = crate::cmdline::get_param("nohz_full") {
            timer::nohz::nohz_full_setup(&arg);
        }

        // Persistent kernel log — /var/log/kmsg, the console tail on
        // disk (klogd kernel thread, 30 s flush period, 256 KiB cap;
        // zero cost on the printk hot path — the flusher walks the
        // ring, the write path no longer does). Covers what pstore
        // cannot: a power loss (RAM contents die) and early-boot
        // deaths before pstore arms. The disk is NEVER written from
        // the panic path — the panic may be the storage stack itself.
        // (After sched::init — the klogd kthread enqueues onto the
        // GRQ; the ext4 root has been up since mount_root_filesystem.)
        // bootsample (config debug_bootsample_window_secs): kernel-side boot-window
        // tick sampler (oh-dbg lane). Arm before the window should start
        // counting; the dump kthread writes /data/perf.data at window
        // end and powers off. Compile-out class (debug-bootsample
        // feature) of the release-gate consolidation: release builds
        // carry none of it.
        #[cfg(feature = "debug-bootsample")]
        {
            debug::bootsample::init();
        }

        {
            printk::persistent_log_init();
            print_status(
                "printk",
                &format!(
                    "persistent log /var/log/kmsg ({})",
                    if printk::persistent_log_running() {
                        "klogd"
                    } else {
                        "off — klogd failed"
                    }
                ),
                printk::persistent_log_running(),
            );
        }

        // Initialize IPC subsystem
        {
            ipc::init();
            print_status("ipc", "System V + POSIX MQ", true);
        }

        // Start secondary CPUs via SBI HSM (must be after scheduler init).
        // Secondary CPUs call init_secondary() which does kmalloc (pid_hash_insert),
        // but they do NOT enable timer interrupts until cpu_idle_loop(),
        // so they won't participate in scheduling until boot CPU is ready.
        // (start_secondaries emits its own structured status row.)
        // hbpwatch: parse hbpwatch= and arm the BSP's DR0/DR7 BEFORE
        // secondaries come up (each AP arms its own in init_secondary;
        // DRs are per-CPU so wide = arm everywhere).
        crate::debug::hbpwatch::init_from_cmdline();
        crate::debug::hbpwatch::arm_this_cpu();
        arch::smp::start_secondaries();

        // aarch64: drop boot.S's early TTBR0 identity window now that
        // every core is high-VA (the secondary stubs were the last
        // physical-PC consumers). From here a low-address kernel
        // usercopy faults → exception-table fixup → -EFAULT, instead of
        // reading flash through the identity map.
        #[cfg(feature = "aarch64")]
        arch::mm::teardown_early_identity_map();

        // Initialize ksoftirqd per-CPU threads (must be after start_secondaries
        // because wake_up sends IPIs to target CPUs, which must be online).
        {
            interrupt::ksoftirqd::init();
            print_status("softirq", "ksoftirqd per-CPU threads", true);
        }

        // RT-plan R5: activate forced per-IRQ threading. IRQ
        // registrations run long before sched::init (the serial line,
        // the virtio probes), so their per-IRQ threads deferred to here;
        // until this point the dispatchers' inline fallbacks ran every
        // action in hardirq. No-op unless irqthread=1.
        {
            interrupt::irqthread::boot_init();
        }

        // Start the hung-task detector kthread here (late boot — after
        // secondaries are online, same context as ksoftirqd; the early
        // debug::init() slot runs BEFORE start_secondaries so its wake_up
        // IPIs could target offline CPUs). Its sleep loop is timer-driven.
        // Boot-start class (config::DEBUG_HUNG_TASK) of the release-gate
        // consolidation: release default OFF (2026-11-29 directive), the
        // DEBUG=1 profile starts it; /proc/sys/kernel/hung_task_* sysctls
        // stay present either way.
        if crate::config::DEBUG_HUNG_TASK {
            crate::debug::hung_task::init();
            print_status("dfx", "khungtaskd hung-task detector", true);
        }

        // panicdrill (panic-chain lane): the synthetic panic shapes fire
        // from a kthread spawned in THIS slot — secondaries online, the
        // same context discipline as khungtaskd. Inert unless the
        // panicdrill= boot parameter arms a shape.
        {
            crate::debug::panicdrill::init_from_cmdline();
        }

        // fd-table retire reaper (fs/fdreap): every close/dup2
        // displacement parks the removed occupant for a post-grace
        // drop. Late-boot slot for the same reason as khungtaskd — its
        // sleeps and grace waits need secondaries online; it must be up
        // before the first userspace close (until then parks take the
        // inline bounded-grace fallback).
        // The RCU grace-period kthread (rcu_spawn_gp_kthread): same
        // late-boot slot as the reapers — it sleeps on a wait queue, so it
        // needs the scheduler and the secondaries online. Every grace
        // period until now was vacuous (nothing waited for one this early).
        if crate::sync::rcu::rcu_spawn_gp_kthread() {
            print_status("sync", "rcu_sched grace-period kthread", true);
        } else {
            print_status("sync", "rcu_sched grace-period kthread", false);
        }

        {
            crate::fs::fdreap::init();
            print_status("fs", "fdreapd fd retire reaper", true);
        }

        // Enable external interrupts
        {
            arch::trap::enable_external_interrupt();
        }

        // ========== Graphics System Initialization (VirtIO-GPU) ==========
        // Arch-generic: the PCI transport honors firmware BARs on x86_64
        // (same path that brought up virtio-blk) and self-assigned BARs on
        // riscv64.
        {
            // Probe VirtIO-GPU device
            if let Some(mut gpu_device) = drivers::gpu::probe_virtio_gpu() {
                print_status("driver", "virtio-gpu probed", true);
                // Initialize framebuffer
                if let Some(fb_info) = gpu_device.init_framebuffer() {
                    print_status("gpu", &format!("{}x{} 32bpp framebuffer", fb_info.width, fb_info.height), true);
                    // Save framebuffer info for userspace mmap
                    drivers::gpu::set_framebuffer_info(*fb_info);
                    // Save GPU device for refresh
                    drivers::gpu::set_gpu_device(gpu_device);
                } else {
                    print_status("gpu", "framebuffer init failed", false);
                }
            } else {
                print_status("driver", "virtio-gpu not found", false);
            }
        }

        // ========== Initialize Input System ==========
        {
            // Initialize PS/2 driver (does nothing on RISC-V)
            drivers::input::init();

            // Initialize devfs (must be before evdev initialization)
            fs::devfs::init();
            printk::init_kmsg_device();
            print_status("fs", "devfs mounted /dev", true);
            // /dev/fb0 — framebuffer char device (registered when the GPU
            // initialized successfully above)
            if drivers::gpu::get_framebuffer_info().is_some() {
                match drivers::gpu::fbdev::init_fbdev() {
                    Ok(()) => print_status("driver", "/dev/fb0 registered", true),
                    Err(()) => print_status("driver", "/dev/fb0 registration failed", false),
                }
                // DRM/KMS nodes for the OpenHarmony display HDI (composer
                // opens card0, the gbm gralloc opens renderD128). Needs
                // the virtio-gpu device for the page-flip path.
                match drivers::drm::init_drm() {
                    Ok(()) => print_status("driver", "/dev/dri/card0 + renderD128 registered", true),
                    Err(()) => print_status("driver", "/dev/dri registration failed", false),
                }
            }

            // Build dentry tree for devfs
            if let Some(root_entry) = fs::devfs::get_root_entry() {
                fs::vfs::vfs_mount("/dev", fs::devfs::create_root_inode(&root_entry),
                    fs::mount::MntFlags::new(0));
            }

            // Mount devpts at /dev/pts: the pty slaves are made in that
            // instance (fs/pty.rs ptmx_open, tmpfs::devpts_pty_new), and
            // the open of a master needs an instance at "pts" next to it
            // (tmpfs::devpts_acquire, the reference's ENODEV otherwise).
            // The reference leaves this mount to init; the minimal
            // systems here have no init that mounts anything, so the boot
            // does it for them, as for /dev/shm below. A service manager
            // mounts its own instance over it.
            {
                let devpts_result = fs::mount::do_mount("devpts", "/dev/pts", "devpts", 0, None);
                print_status("fs", "devpts mounted /dev/pts", devpts_result.is_ok());
            }

            // Mount tmpfs at /dev/shm (P0-6): backing store for POSIX
            // shm_open — musl's libc maps shm_open("/name") onto
            // /dev/shm/name, so a working tmpfs there is all the kernel
            // needs to provide. Independent instance per do_mount.
            {
                let shm_result = fs::mount::do_mount("none", "/dev/shm", "tmpfs", 0, None);
                print_status("fs", "tmpfs mounted /dev/shm", shm_result.is_ok());
            }

            // Mount tmpfs at /run (U2): systemd's runtime-state
            // directory (/run/systemd, /run/udev, pidfiles). systemd
            // requires a writable /run very early — without it the boot
            // degrades to emergency mode. Mirrors the /dev/shm approach
            // (independent tmpfs instance via do_mount).
            {
                let run_result = fs::mount::do_mount("none", "/run", "tmpfs", 0, None);
                print_status("fs", "tmpfs mounted /run", run_result.is_ok());
            }

            // Initialize VirtIO Input devices
            let (kb_count, ptr_count) = drivers::input::init_virtio_input();

            // evdev nodes exist either way (init_evdev registers the two
            // slots), but an [ok] "driver" line is only honest when real
            // virtio-input hardware backs them — on a headless virt the
            // nodes are unfed stubs.
            if kb_count > 0 || ptr_count > 0 {
                print_status("driver", "evdev /dev/input/event0-1", true);
            } else {
                print_status_ex("driver", "evdev nodes (no input hw)", None);
            }

            if kb_count > 0 {
                print_status("driver", "virtio-keyboard", true);
            } else {
                // No keyboard hardware — a neutral line, NOT an [ok] for a
                // "PS/2 stub" that never existed (there is no PS/2 driver;
                // the old print was boot-table theater).
                print_status_ex("driver", "no keyboard (headless)", None);
            }

            if ptr_count > 0 {
                print_status("driver", "virtio-tablet", true);
            } else {
                print_status_ex("driver", "no pointer (headless)", None);
            }
        }

        // Run all unit tests (disable interrupts to avoid interference)
        #[cfg(feature = "unit-test")]
        {
            arch::trap::disable_timer_interrupt();
            tests::run_all_tests();
            // Panic after tests complete, don't load init
            let failed = tests::get_failed_count();
            if failed > 0 {
                panic!("{} test(s) failed!", failed);
            } else {
                // All tests passed, normal exit
                println!("\nAll tests passed! Halting...");
                // phantom-bits: drain pending softirqs before parking.
                // The irq-exit deferral gate may have left completions
                // armed for ksoftirqd — which can never run inside a
                // pure WFI loop (no schedule() ever happens again), so
                // in-flight block completions stall forever with the
                // virtio wedge watchdog printing until the wrapper
                // timeout (the make-test halt-time VW-WEDGE spam).
                while crate::interrupt::softirq::has_pending_softirqs() {
                    let _ = crate::interrupt::softirq::__do_softirq();
                }
                loop {
                    crate::arch::cpu::wfi();
                }
            }
        }

        // Test user program execution
        {
            // Disable timer interrupt to avoid interfering with user program loading
            arch::trap::disable_timer_interrupt();
            // Timer interrupt will be enabled after init starts
        }

        // ========== Start init process ==========
        {
            // OH Phase 1: init::init() walks the Linux-ordered candidate
            // chain (rdinit= → initrd /init → init= → /sbin/init …) and
            // prints the structured init lines itself (serial-clean: the
            // "ELF loaded"/"enqueued" pair moved next to the candidate
            // outcome so the chosen path can be folded into the line).
            init::init();

            // (The kernel used to print a fake "Welcome / mrsh" shell
            // banner here unconditionally — userspace theater that fired
            // even when init exec had failed. Removed: whatever the boot
            // disk's init prints is the real welcome.)

        }

        println!();

        // Enable OOM killer now that boot is complete
        mm::kswapd::enable_oom();

        // ========== Timer interrupt setup ==========
        // Enable timer interrupts (also sets the first trigger internally)
        arch::trap::enable_timer_interrupt();

        // Signal secondary CPUs that they may now enable their timer interrupts.
        // This must happen AFTER boot CPU has finished all initialization
        // to prevent secondary timer interrupts from interfering with boot.
        // (riscv64 SBI HSM broadcast; x86_64 SIPI secondaries parked in
        // ap_entry64's hlt loop.)
        arch::smp::signal_boot_complete();

        // x86_64 SMP tick check: the per-CPU LAPIC timer was armed just
        // above (enable_timer_interrupt); jiffies must advance under it.
        #[cfg(feature = "x86_64")]
        {
            let t0 = drivers::timer::get_jiffies();
            drivers::intc::apic::delay_ms(150);
            let t1 = drivers::timer::get_jiffies();
            print_status(
                "timer",
                &format!("lapic tick check: {} jiffies / 150ms", t1 - t0),
                t1 > t0,
            );
        }

        // dlspin synthetic-deadlock proof hook (enable_debug_drill_dlspin, D-31).
        // This LATE slot is load-bearing: the holder/waiter kthreads
        // must be schedulable, and secondaries only join the scheduler
        // after signal_boot_complete() above (until then they park in
        // the secondary-entry boot-complete wfi loop — an earlier slot
        // starves them and the wedge never forms; observed on x86_64
        // KVM, 2026-11-08). No-op on every boot that does not ask for
        // it; unit-test builds drive their own instance from
        // run_all_tests instead. Compile-out class (debug-dlspin
        // feature) of the release-gate consolidation.
        #[cfg(feature = "debug-dlspin")]
        crate::debug::dlspin::late_init();

        // NMI hard-lockup detector late slot (x86_64, debug-alignment
        // GAP 1, nmi-watch lane): the pinned nmiwd/N sender threads and
        // the smoke/drill kthreads need secondaries online + the
        // scheduler live (the exact reason dlspin's wedge hook sits in
        // this same slot — see its comment above). The senders' hres
        // wakes are what keeps NMIs flowing from every healthy CPU.
        #[cfg(feature = "x86_64")]
        crate::debug::hardlockup::late_init();

        // ========== Enter scheduler main loop ==========
        // Note: don't use println! here — it might deadlock if printk lock is held

        // Debug messages go to ring buffer only; use `dmesg -n 7` to show on console.
        // Console loglevel is DEFAULT_CONSOLE_LOGLEVEL (KERN_INFO = 6).

        // Boot hart enters idle loop, participates in task scheduling
        sched::cpu_idle_loop();
    }
}

/// x86_64 boot-stack continuation target: entered with rsp on the fresh
/// 4MB kernel stack; shares the original stack contents below it are dead.
#[cfg(feature = "x86_64")]
#[no_mangle]
extern "C" fn boot_stack_continuation() -> ! {
    // The bootstrap identity map (PML4[0]) has outlived every user —
    // unlink it before any syscall ever runs.
    crate::arch::x86_64::mm::mmu_init::drop_bootstrap_identity();
    crate::rust_main_tail()
}

// (The x86_64 "link shim" that lived here — a .weak ret_from_fork
// hlt-loop satisfying the link while arch/x86_64/trap.S did not exist
// yet — is removed: trap.S defines the real .globl ret_from_fork, and a
// .weak definition in the SAME assembly unit as the .globl one is an
// assembler error ("ret_from_fork changed binding to STB_GLOBAL").
// Whether rustc places the two global_asm! blocks into one unit depends
// on codegen-unit partitioning, which shifted when the crate grew
// (main 6f7e4ac3 era): release builds then failed under BOTH lto
// configs until the shim was deleted. Debug builds only passed by
// CGU-placement luck. x86_64 release becomes buildable again.)

// Include platform-specific assembly code
#[cfg(feature = "aarch64")]
use core::arch::global_asm;

// boot/boot.S is assembled by build.rs and linked as the first object
// (duplicate _start otherwise).

// aarch64/trap.S is included from arch/aarch64/trap.rs via global_asm!
// (it needs the PtRegs frame offsets interpolated from Rust constants).

/// Kernel reservation at the RAM base (OpenSBI + kernel on riscv64; low
/// memory + kernel on x86_64) and the heap's physical base.
///
/// RUX-RISCV-LAYOUT (sched-riscv): the reservation and the heap base were
/// 12MB/0x80C00000 while boot.S's early page tables map a 6-PMD (12MB)
/// image window ending at phys 0x80E00000 — the heap sat 2MB INSIDE the
/// image window. The kernel image (.bss incl. the boot stack) grew past
/// 0x80C00000 (normal build +0x1e120, unit-test build +0x5d090), so kernel
/// statics and the boot-stack physically shared pages with the FIRST
/// 123-362KB of heap allocations: every early heap object (root dentry,
/// BTreeMap nodes, the first slab entries) was scribbled by static writes
/// and vice versa. That single overlap produced the whole riscv64
/// corruption family: "POISONED rq entry" fed by garbage queue entries,
/// dentry-mount spinlock deadlocks (lock word stomped by a static), the
/// sysfs-init BTreeMap panic ("range end index 204 out of range for slice
/// of length 11" — a leaf whose len word was overwritten), and the
/// unit-test boot panics. Move the heap base to the image-window end and
/// extend the reservation to meet it — no free gap opens between the
/// kernel reservation and the heap (the earlier failed 0x80E00000 attempt
/// left [0x80C00000,0x80E00000) free, the vmemmap backing search grabbed
/// it, and Page::init_free walked descriptors over live heap pages).
/// RUX-RISCV-LAYOUT-2: the unit-test build later outgrew the 12MB window
/// itself (image end 0xffffffff80c17000 on main@298b69fe; the boot stack
/// top sat unmapped and rust_main's first stack push faulted into an
/// infinite trap_entry frame-push recursion). Window/heap/reservation
/// moved 12MB->14MB together; riscv64 linker.ld now ASSERTs _end against
/// the window so the next outgrowth fails the build.
/// RUX-RISCV-LAYOUT-3 (dfx): the full kernel symbol table (~3.1MB of
/// .rodata) entered the default image and did not fit the 1.45MB left
/// under the 14MB window (a 1MiB name cap covered only the first ~1.7MB
/// of .text — hot-path frames symbolized to '?'). Window/heap/reservation
/// moved 14MB->18MB together (boot.S both PMD tables, linker.ld ASSERT,
/// memory_layout.rs, buddy_allocator.rs).
// RUX-RISCV-LAYOUT-5: image window 20MB->24MB; reserve 22MB->26MB
// (0x81a00000 heap base - 0x80000000 RAM base), heap phys moved together.
// RUX-RISCV-LAYOUT-7 GAP FIX (94th session): the 89th's LAYOUT-7 moved
// the heap 0x81a00000 -> 0x81c00000 and the window 24MB -> 28MB but
// MISSED THIS SITE — the reserve stayed 26MB, leaving a 2MB free gap
// [0x81a00000, 0x81c00000) between reservation end and heap start: the
// vmemmap backing search grabbed the gap and Page::init_free walked
// descriptors over live heap pages (the documented corruption family
// in memory_layout.rs's HEAP_START note) — the riscv64 make-test
// boot-panic bisected to 45fa58be. Heap now at the 28MB window end
// (0x81e00000, the coordinator's proven layout-hunt pattern), reserve
// 30MB = heap base - RAM base: no gap, heap at/above window end.
#[cfg(feature = "riscv64")]
// RUX-RISCV-LAYOUT-8 (cov campaign): window 28MB -> 32MB, heap at the
// window end 0x82200000; reserve = heap base - RAM base = 34MB, no gap.
const KERNEL_RESERVE_SIZE: usize = 0x220_0000; // 34MB
#[cfg(feature = "x86_64")]
// 30MB -> 40MB (layout-hunt 2026-11-10): the SMP8 const-block arrays pushed
// the image to 31.4MB; the 30MB reserve left 368KB of live .bss unreserved
// and the buddy handed it out (kernel statics corrupted at boot). The
// memblock reserve now tracks the REAL image end — this const is the
// documented minimum and the linker.ld ASSERT bound; grow them together.
// dio-data (2026-11-15): the value below was 0x2800_0000 (640 MB) — a
// one-digit typo for 0x280_0000 (40 MB) that survived since 2df7b6123.
// The x86_64 boot reserved [0, 640 MB) around a ~32 MB image, so a 2G
// machine seeded only 351 MB into the buddy (memblock dump: reserved
// [0, 0x2c021000) + [0x40000000, 0x7e000000), available 351 MB) — every
// memory-heavy guest (dio_read's 300 MB, the OH images) OOM'd against
// phantom scarcity. This is the x86_64 engine of the "fake OOM at
// ~342 MB/2G" family.
const KERNEL_RESERVE_SIZE: usize = 0x280_0000; // 40MB
/// Effective (RAM-clamped) static-region sizes computed by the early
/// boot block from the discovered memory map (layout.rs
/// effective_static_regions). HEAP_SIZE_EFF feeds the heap buddy's
/// window; HEAP_SLAB_END_EFF feeds the zone's start.
static HEAP_SIZE_EFF: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(crate::config::KERNEL_HEAP_SIZE);
static HEAP_SLAB_END_EFF: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
/// Effective heap window BASE (physical). The compile-time KERNEL_HEAP_PHYS
/// by default; the small-RAM relocation target when the discovered memory
/// map has no room for the static window (the -m 1G family: x86_64 q35
/// usable RAM ends 0x3ffdc000, the window starts 0x40000000 — the clamp
/// carved nothing, the heap never initialized, and the first post-heap
/// allocation, the 4MB boot kstack, panicked with "heap 0K"). Consumed by
/// the buddy init, the slab init, and the layout init below.
static HEAP_BASE_EFF: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(KERNEL_HEAP_PHYS);

/// Base VA the x86_64 switch-path address screens test against: the LIVE
/// heap window base (the compile-time window, or the small-RAM relocation
/// target — see the early boot block). The screens are update_rsp0's
/// kernel-stack screen and the two heap-Task classifications on the
/// switch-in / re-offer paths. A compile-time constant stops matching the
/// moment the window relocates: update_rsp0 then rejects every heap stack
/// top and leaves the previous task's rsp0 installed — the stale-rsp0
/// family it exists to prevent. On other architectures the helper keeps
/// the screens' historical constant, a range no kernel address there ever
/// fell into, so those screens stay inert exactly as before.
pub(crate) fn heap_window_screen_base() -> usize {
    if cfg!(feature = "x86_64") {
        HEAP_BASE_EFF.load(core::sync::atomic::Ordering::Relaxed) + arch::mm::VA_PA_OFFSET
    } else {
        0xffff_8880_4000_0000
    }
}

#[cfg(feature = "riscv64")]
// LAYOUT-8 (restored): the unsafe-collection campaign's contract wrappers
// pushed the image end to 0x81e01000, one page past the LAYOUT-7 heap base —
// the heap moves to the 32MB window end (0x8220_0000), inside the existing
// 34MB reserve (heap base - RAM base = 34MB, no gap). ~4MB headroom.
// LAYOUT-7 GAP FIX: 0x81c0_0000 -> 0x81e0_0000 (the 28MB window end).
// 2026-11-27 arch unsafe consolidation: the image grew one page past
// 0x81e0_0000 (the overlap guard fired) — but the RUNTIME heap lives at
// the 32MB window end 0x8220_0000 (memory_layout::HEAP_START /
// buddy_allocator's KERNEL_HEAP_PHYS), so align this constant with the
// real heap base instead of moving the heap (moving it leaves an
// unclaimed gap that the vmemmap backing search grabs — the documented
// vmemmap-gap corruption family; first block read then faults).
const KERNEL_HEAP_PHYS: usize = 0x8220_0000;
#[cfg(feature = "x86_64")]
const KERNEL_HEAP_PHYS: usize = 0x4000_0000;
// aarch64: kernel window is [0x4008_0000, 0x4280_0000) (32MB; the
// aarch64 linker.ld ASSERTs the image fits). Heap follows the window.
#[cfg(feature = "aarch64")]
const KERNEL_HEAP_PHYS: usize = 0x4280_0000;

/// Physical base of RAM and the kernel's physical load address, per arch.
#[cfg(feature = "riscv64")]
const MEMORY_PHYS_BASE: usize = 0x8000_0000;
#[cfg(feature = "riscv64")]
const KERNEL_PHYS_LOAD_ADDR: usize = 0x8020_0000;
#[cfg(feature = "x86_64")]
const MEMORY_PHYS_BASE: usize = 0x0000_0000;
#[cfg(feature = "x86_64")]
const KERNEL_PHYS_LOAD_ADDR: usize = 0x0020_0000; // multiboot1 LMA
#[cfg(feature = "aarch64")]
const MEMORY_PHYS_BASE: usize = 0x4000_0000;
#[cfg(feature = "aarch64")]
const KERNEL_PHYS_LOAD_ADDR: usize = 0x4008_0000; // RAM base + text_offset

/// Usable memory regions from the multiboot/e820 map (x86_64).
///
/// Allocation-free: this runs BEFORE the heap exists (setup_linear_mapping
/// needs the regions first). Fill a static BSS array instead of collecting
/// into a Vec.
#[cfg(feature = "x86_64")]
fn x86_boot_memory_regions() -> &'static [cmdline::MemoryRegion] {
    // The static table and its early-boot fill live in the framework
    // module (INV-BOOT-REGIONS-1).
    boot_edges::regions_from_arch_boot()
}

/// x86_64 boot diagnostic: print the e820 map the kernel seeded from.
#[cfg(feature = "x86_64")]
fn x86_dump_regions() {
    for (i, r) in arch::boot::boot_memory_regions().iter().enumerate() {
        crate::pr_err!(
            "e820[{}] {:#x}-{:#x} usable={}",
            i, r.start, r.end, r.usable
        );
    }
}

// Kernel main function
/// asm `sym` forward: x86 boot.S references crate::rust_main at
/// COMPILE time — inside the lib crate the name resolves here, and the
/// BIN's rust_main (the real entry, with registration) carries this
/// symbol via the linker... no: sym needs the address. Simplest sound
/// shape: the lib's forward IS the bin's target because the BIN
/// re-exports it — instead the boot entry calls a lib-owned no_mangle
/// trampoline that the bin's constructor story doesn't need: the
/// trampoline dispatches through the registered seam table, which is
/// the flip's shape anyway.
#[no_mangle]
pub extern "C" fn rust_main() -> ! {
    // (lib/bin split + flip: the asm entries (all arches) call THIS
    // symbol. For the pre-service-crate milestone it forwards to the
    // impl directly; when the service crate lands, the seam
    // registration runs here — the LIB owns the symbol so boot.S's
    // compile-time sym reference resolves, and registration does not
    // need the bin at all: the table's OnceSlot lives in this crate.)
    crate::syscall::seam_register_default();
    rust_main_impl()
}

/// The framework entry body (everything the old rust_main did).
pub extern "C" fn rust_main_impl() -> ! {
    // Initialize SMP (multi-core support) - must run first!
    // On QEMU virt, OpenSBI only starts one hart into S-mode.
    // Other harts will be started later via SBI HSM.
    arch::smp::init();

    // Initialize per-CPU interrupt stacks (must be before any traps)
    arch::smp::init_per_cpu_intr_stacks();

    // ========== The following code is only executed by the boot hart ==========

    // Initialize console (must be first, so other initialization can print)
    console::init();
    printk::init();
    printk::init_logger();

    // Print boot banner with ASCII art logo (batched TX — perf-console:
    // the banner is ~400 bytes; the old per-byte putchar loop paid a
    // UART irqsave lock pair plus per-byte register traffic per byte)
    {
        use crate::console::puts_bytes;

        // ANSI colors
        const CYAN: &[u8] = b"\x1b[36m";
        const BOLD: &[u8] = b"\x1b[1m";
        const GREEN: &[u8] = b"\x1b[32m";
        const RESET: &[u8] = b"\x1b[0m";

        // Print logo in cyan bold
        puts_bytes(CYAN);
        puts_bytes(BOLD);

        // ASCII Art Logo - RUX (using UTF-8 block character)
        // Block = 0xE2 0x96 0x88 (3 bytes in UTF-8)
        const L1: &[u8] = b"\n\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88  \xe2\x96\x88\xe2\x96\x88    \xe2\x96\x88\xe2\x96\x88 \xe2\x96\x88\xe2\x96\x88   \xe2\x96\x88\xe2\x96\x88\n";
        const L2: &[u8] = b"\xe2\x96\x88\xe2\x96\x88   \xe2\x96\x88\xe2\x96\x88 \xe2\x96\x88\xe2\x96\x88    \xe2\x96\x88\xe2\x96\x88  \xe2\x96\x88\xe2\x96\x88 \xe2\x96\x88\xe2\x96\x88\n";
        const L3: &[u8] = b"\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88  \xe2\x96\x88\xe2\x96\x88    \xe2\x96\x88\xe2\x96\x88   \xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\n";
        const L4: &[u8] = b"\xe2\x96\x88\xe2\x96\x88   \xe2\x96\x88\xe2\x96\x88 \xe2\x96\x88\xe2\x96\x88    \xe2\x96\x88\xe2\x96\x88  \xe2\x96\x88\xe2\x96\x88 \xe2\x96\x88\xe2\x96\x88\n";
        const L5: &[u8] = b"\xe2\x96\x88\xe2\x96\x88   \xe2\x96\x88\xe2\x96\x88  \xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88\xe2\x96\x88  \xe2\x96\x88\xe2\x96\x88   \xe2\x96\x88\xe2\x96\x88\n";

        puts_bytes(L1);
        puts_bytes(L2);
        puts_bytes(L3);
        puts_bytes(L4);
        puts_bytes(L5);

        // Reset before version info
        puts_bytes(RESET);

        // Print version info
        puts_bytes(GREEN);
        // Arch label cfg-gated per build features (see the welcome-message
        // note on why not config::TARGET_PLATFORM); the riscv64 string is
        // unchanged byte-for-byte.
        #[cfg(feature = "x86_64")]
        const VERSION: &[u8] = b"  [ x86_64 | POSIX Compatible | v";
        #[cfg(feature = "aarch64")]
        const VERSION: &[u8] = b"  [ AArch64 | POSIX Compatible | v";
        #[cfg(not(any(feature = "x86_64", feature = "aarch64")))]
        const VERSION: &[u8] = b"  [ RISC-V 64-bit | POSIX Compatible | v";
        puts_bytes(VERSION);
        puts_bytes(env!("CARGO_PKG_VERSION").as_bytes());
        const END: &[u8] = b" ]\n\n";
        puts_bytes(END);

        // Build identity — the commit this binary was cut from and the
        // profile it was compiled with. A booted kernel that cannot name
        // its own source tree is how a STALE binary gets mistaken for a
        // fresh one: the boot shows the old behaviour while the checked
        // out tree already carries the fix (ttydev lane, 2026-11-16: an
        // x86 bzImage built before the uevent/netlink merge was booted
        // with the post-merge tree, and the dev-ttyS0.device timeout was
        // blamed on the tree instead of on the binary).
        puts_bytes(GREEN);
        puts_bytes(b"  build ");
        puts_bytes(option_env!("RUX_GIT_COMMIT").unwrap_or("unknown").as_bytes());
        puts_bytes(b" ");
        puts_bytes(option_env!("RUX_BUILD_PROFILE").unwrap_or("unknown").as_bytes());
        puts_bytes(b" ");
        puts_bytes(option_env!("BUILD_TIME").unwrap_or("unknown").as_bytes());
        puts_bytes(b"\n");
        puts_bytes(RESET);
    }

    // Initialize trap handling
    arch::trap::init();

    arch::trap::init_syscall();

    // Initialize MMU (must be before heap initialization)
    arch::mm::init();

    // Set va_pa_offset so phys_to_virt() works for subsequent initialization
    // This must be done before any code that uses phys_to_virt() or
    // accesses physical memory via linear mapping
    boot_edges::set_va_pa_offset();

    // ===== Setup linear mapping BEFORE heap (heap needs phys_to_virt) =====
    // paging_init approach:
    // 1. Initialize memblock
    // 2. Parse memory regions from DTB
    // 3. Create linear mapping at PAGE_OFFSET
    {
        // Initialize memblock
        mm::memblock_init();

        // Acquire the boot memory map: FDT on riscv64 (DTB is mapped by
        // boot.S's early page table at its physical address), the
        // bootloader-provided multiboot/e820 map (copied to BSS by
        // early_boot_init) on x86_64.
        #[cfg(feature = "riscv64")]
        let dtb_phys = arch::boot::get_dtb_pointer();
        #[cfg(feature = "riscv64")]
        let memory_regions = cmdline::parse_memory_regions(dtb_phys);
        // aarch64: QEMU passes the DTB in x0; the same generic FDT parser
        // walks /memory (cmdline.rs is arch-neutral).
        #[cfg(feature = "aarch64")]
        let dtb_phys = arch::boot::get_dtb_pointer();
        #[cfg(feature = "aarch64")]
        let memory_regions = cmdline::parse_memory_regions(dtb_phys);
        // Prime the V-extension capability from the same DTB (vext.rs):
        // misa is not S-mode readable, so the ISA string is the source.
        #[cfg(feature = "riscv64")]
        arch::riscv64::vext::prime_hart_has_v(dtb_phys);
        #[cfg(feature = "x86_64")]
        let memory_regions = x86_boot_memory_regions();
        #[cfg(feature = "x86_64")]
        x86_dump_regions();

        // Add memory regions to memblock
        for region in memory_regions.iter() {
            mm::memblock_add(region.base, region.size).ok();
        }


        // OH Phase 1 prereq: discover the boot initrd (QEMU `-initrd` puts
        // linux,initrd-start/end into /chosen) and reserve its pages BEFORE
        // the zone allocator exists — init_zone_system hands every
        // memblock-free page to the buddy allocator, and the image is only
        // consumed (unpacked into the rootfs) much later, after rootfs
        // init. Runs on the early identity mapping, hence the physical
        // dtb pointer like parse_memory_regions above.
        #[cfg(any(feature = "riscv64", feature = "aarch64"))]
        {
            let dtb_phys = arch::boot::get_dtb_pointer();
            if let Some((start, end)) = cmdline::parse_initrd_region(dtb_phys) {
                let size = end - start;
                if mm::memblock_reserve(start, size).is_ok() {
                    // No print here — the heap does not exist yet (the
                    // unpack status line after rootfs init reports it).
                    initrd::set_region(start, end);
                }
            }
        }

        // x86_64 twin: QEMU's linuxboot ROM fills the boot_params zero page
        // at 0x10000 — ramdisk_image @ +0x218, ramdisk_size @ +0x21C
        // (INV-BOOT-ZEROPAGE-1 in the framework module).
        #[cfg(feature = "x86_64")]
        {
            if let Some((image, size)) = boot_edges::zeropage_initrd_hint() {
                let end = image + size;
                if mm::memblock_reserve(image, size).is_ok() {
                    initrd::set_region(image, end);
                }
            }
        }

        // Reserve memory regions (kernel, heap, slab). Static regions are
        // clamped to the discovered memory map (-m 512M panic family: the
        // config heap window extended past RAM, reserved nonexistent DRAM
        // in memblock, and underflowed layout init). Same helper as
        // layout::init_from_memblock — the two must not drift apart.
        let phys_end = memory_regions
            .iter()
            .map(|r| r.base + r.size)
            .max()
            .unwrap_or(0);
        // Contiguous-usable clamp: the carve must not cross a memory hole
        // (x86_64 q35 4G: usable ends 0x7ffcd000, hole to 0x80000000, more
        // RAM above 4G — a span bound alone put the heap tail + slab in
        // unmapped hole DRAM; writes faulted at first-frame composition,
        // rs-egl r12/r13/r15). On hole-free machines (riscv64) the region
        // end equals the span end and this is a no-op.
        let mut heap_base = KERNEL_HEAP_PHYS;
        let mut heap_region_end = mm::layout::heap_region_end(&memory_regions, heap_base);
        // Small-RAM relocation (the -m 1G family): the compile-time heap
        // window base can sit in NO usable region (x86_64 q35 -m 1G: usable
        // RAM ends 0x3ffdc000, the window starts 0x40000000). The clamp then
        // carves nothing, the heap never initializes, and the first
        // post-heap allocation — the 4MB boot kstack — panics with
        // "heap 0K" (stab-r10 2026-12-11). Pick a new base instead: walk
        // the usable regions low to high, split each into the sub-ranges
        // memblock has NOT reserved yet (kernel image + low memory, the
        // initrd — its bytes are consumed long after the heap is live), and
        // take the first 16MB-aligned base whose carve fits inside one
        // free sub-range. The carve itself is still sized by the SAME
        // effective_static_regions call, bounded by the sub-range end; the
        // clamp stays the one sizing authority (memory_regions is
        // usable-only on every arch, see regions_from_arch_boot /
        // cmdline::parse_memory_regions).
        // x86_64-only: it is the one arch whose fixed window base can fall
        // outside RAM (1GB window vs a variable RAM end). riscv64/aarch64
        // place the window a fixed 34MB into RAM, inside every supported
        // machine, and kernel_image_phys_end is an x86_64 symbol.
        #[cfg(feature = "x86_64")]
        if heap_region_end == 0 {
            // Mirror effective_static_regions' internal constants: a
            // candidate is viable only if MIN_HEAP + slab + user zone fit.
            const RELOC_ALIGN: usize = 16 * 1024 * 1024;
            const RELOC_MIN_HEAP: usize = 32 * 1024 * 1024;
            const RELOC_MIN_USER_ZONE: usize = 16 * 1024 * 1024;
            let span_size = phys_end.saturating_sub(MEMORY_PHYS_BASE);
            let min_total = RELOC_MIN_HEAP + mm::layout::DEFAULT_SLAB_SIZE + RELOC_MIN_USER_ZONE;
            // The pstore carve [image end, +128K) is reserved only AFTER
            // the heap below — start above it here.
            let low_bound = ((arch::mm::mmu_init::kernel_image_phys_end() as usize)
                + crate::debug::pstore::PSTORE_RAM_SIZE
                + RELOC_ALIGN
                - 1)
                & !(RELOC_ALIGN - 1);
            'relocate: for region in memory_regions.iter() {
                let rend = region.base.saturating_add(region.size);
                let mut free_start = region.base.max(low_bound);
                // Skip the reserved ranges covering the start.
                loop {
                    let cover_end = mm::memblock::memblock()
                        .reserved()
                        .iter()
                        .map(|r| (r.base, r.end()))
                        // empty reserved ranges carry no progress
                        .filter(|&(s, e)| s < e && s <= free_start && e > free_start)
                        .map(|(_, e)| e)
                        .max();
                    match cover_end {
                        Some(e) => free_start = e,
                        None => break,
                    }
                }
                while free_start < rend {
                    // The next reserved range inside this region ends the
                    // free sub-range.
                    let blocker = mm::memblock::memblock()
                        .reserved()
                        .iter()
                        .map(|r| (r.base, r.end()))
                        .filter(|&(s, e)| s < e && s >= free_start && s < rend)
                        .min_by_key(|&(s, _)| s);
                    let free_end = blocker.map_or(rend, |(s, _)| s);
                    let base = (free_start + RELOC_ALIGN - 1) & !(RELOC_ALIGN - 1);
                    if base.saturating_add(min_total) <= free_end {
                        let eff_try = mm::layout::effective_static_regions(
                            MEMORY_PHYS_BASE,
                            span_size,
                            base,
                            free_end,
                        );
                        if eff_try.heap_size >= RELOC_MIN_HEAP {
                            pr_err!(
                                "boot: heap window {:#x} outside RAM — relocated to {:#x} (heap {}MB)",
                                KERNEL_HEAP_PHYS, base, eff_try.heap_size >> 20
                            );
                            heap_base = base;
                            heap_region_end = free_end;
                            break 'relocate;
                        }
                    }
                    match blocker {
                        Some((_, e)) => free_start = e,
                        None => break,
                    }
                }
            }
            if heap_region_end == 0 {
                panic!(
                    "x86_64: no free memory fits the kernel heap window — the static base {:#x} is outside usable RAM and no usable region has {}MB free above the kernel image",
                    KERNEL_HEAP_PHYS, min_total >> 20
                );
            }
        }
        HEAP_BASE_EFF.store(heap_base, core::sync::atomic::Ordering::Release);
        let eff = mm::layout::effective_static_regions(
            MEMORY_PHYS_BASE,
            phys_end.saturating_sub(MEMORY_PHYS_BASE),
            heap_base,
            heap_region_end,
        );
        let heap_start = eff.heap_start;
        let heap_size = eff.heap_size;
        let slab_start = eff.slab_start;
        let slab_size = eff.slab_size;

        #[cfg(feature = "riscv64")]
        mm::memblock_reserve(0x80000000, KERNEL_RESERVE_SIZE).ok();  // OpenSBI + kernel
        // x86_64 (layout-hunt 2026-11-10): the static 30MB window silently
        // fell behind the real image (31.4MB after the SMP8 const-block
        // arrays). The unreserved 368KB tail of live .bss was seeded into
        // the buddy and handed out; the first allocations wrote over kernel
        // statics (kernel_layout() garbage -> exec ENOMEM "ELF corruption"
        // misread). Reserve the REAL image end (linker symbol, 2MB-aligned),
        // never a chasing constant. KERNEL_RESERVE_SIZE stays as the
        // documented minimum; linker.ld now ASSERTs the image against it so
        // the next outgrowth fails the build instead of corrupting boots.
        #[cfg(feature = "x86_64")]
        {
            let image_end = arch::mm::mmu_init::kernel_image_phys_end() as usize;
            let reserve_size = core::cmp::max(KERNEL_RESERVE_SIZE, image_end);
            if image_end > KERNEL_RESERVE_SIZE {
                pr_err!(
                    "boot: kernel image {:#x} exceeds KERNEL_RESERVE_SIZE {:#x} — reserving to {:#x} (bump the const + linker window)",
                    image_end, KERNEL_RESERVE_SIZE, reserve_size
                );
            }
            // Hard architectural bound: the static carve (heap at
            // KERNEL_HEAP_PHYS) must never be reached by the image.
            if image_end + (64 << 20) > KERNEL_HEAP_PHYS {
                panic!(
                    "x86_64 kernel image end {:#x} too close to heap base {:#x} — move KERNEL_HEAP_PHYS",
                    image_end, KERNEL_HEAP_PHYS
                );
            }
            mm::memblock_reserve(0, reserve_size).ok(); // low memory + kernel (real image end)
        }
        // aarch64: image window + bring-up heap + slab — without this
        // memblock_find_in_range hands out the RAM base and vmemmap's
        // zeroing wipes the running kernel (the silent-boot hang).
        #[cfg(feature = "aarch64")]
        {
            const AARCH64_STATIC_TOP: usize = 0x4280_0000 + (128 << 20) + (4 << 20);
            mm::memblock_reserve(0x4000_0000, AARCH64_STATIC_TOP - 0x4000_0000).ok();
        }
        if heap_size > 0 {
            mm::memblock_reserve(heap_start, heap_size).ok(); // Heap
        }
        if slab_size > 0 {
            mm::memblock_reserve(slab_start, slab_size).ok(); // Slab
        }

        // pstore-lite (riscv64): the 128 KiB below the DTB — the FDT
        // address is fixed per machine config (2 MiB below RAM end on
        // virt), so the region is at the same physical address every
        // boot and the next boot's firmware rewrite of the DTB cannot
        // touch it. Reserved BEFORE the zone allocator seeds (only
        // memblock-free pages reach the buddy).
        #[cfg(feature = "riscv64")]
        {
            let dtb_phys = arch::boot::get_dtb_pointer();
            if let Some((base, size)) =
                debug::pstore::reserve(dtb_phys as usize, heap_start + heap_size + slab_size)
            {
                mm::memblock_reserve(base, size).ok();
            }
        }
        // pstore-lite (x86_64): no firmware block sits at a fixed low
        // address (QEMU rebuilds the ACPI tables near the top of low
        // RAM every boot) — the deterministic anchor is the kernel
        // image itself: loaded at its link-time physical address, size
        // a build constant, so kernel_image_phys_end() (the mapping's
        // own authority) names the same address every boot. The carve
        // [image end, +128 KiB) sits inside the dead window the 30 MB
        // KERNEL_RESERVE already keeps from the buddy; skipped when an
        // -initrd boot placed its image there (the zero page named the
        // range above). Design note: Tranche 5 in
        // docs/development/dfx-linux-alignment-plan.md.
        #[cfg(feature = "x86_64")]
        {
            let base = arch::mm::kernel_image_phys_end() as usize;
            let overlaps_initrd = crate::initrd::region()
                .is_some_and(|(s, e)| s < base + debug::pstore::PSTORE_RAM_SIZE && e > base);
            if !overlaps_initrd {
                if let Some((base, size)) = debug::pstore::reserve_at(base) {
                    mm::memblock_reserve(base, size).ok();
                }
            }
        }
        HEAP_SIZE_EFF.store(heap_size, core::sync::atomic::Ordering::Release);
        HEAP_SLAB_END_EFF.store(
            heap_start + heap_size + slab_size,
            core::sync::atomic::Ordering::Release,
        );

        // Stay in Early stage for setup_linear_mapping (static BSS arrays always accessible)
        // Don't switch to Fixmap yet — Fixmap stage uses identity mapping which
        // doesn't exist in the permanent page table

        // Setup linear mapping (PAGE_OFFSET region)
        arch::mm::setup_linear_mapping(&memory_regions);

        // aarch64 bring-up (port plan stage 2): the heap window is now
        // covered by the linear map; initialize the buddy with a
        // conservative window that is real RAM on every -m we boot. The
        // precise clamp below re-derives layout numbers, but init_sized is
        // idempotent-guarded, so this stands as the definitive init.
        #[cfg(feature = "aarch64")]
        {
            const BRINGUP_HEAP: usize = 128 * 1024 * 1024;
            mm::init_heap_sized(BRINGUP_HEAP);
        }

        // Now switch to fixmap stage (linear mapping is available)
        arch::mm::pt_ops_set_fixmap();

        // Calculate total physical memory for later use
        let total_phys_memory: usize = memory_regions.iter().map(|r| r.size).sum();
    }

    // Now linear mapping is available, phys_to_virt() works for all physical memory
    // Initialize heap allocator (window clamped to discovered RAM — the
    // buddy must never cover DRAM past the memory map).
    mm::init_heap_sized_at(
        HEAP_BASE_EFF.load(core::sync::atomic::Ordering::Acquire) + arch::mm::VA_PA_OFFSET,
        HEAP_SIZE_EFF.load(core::sync::atomic::Ordering::Acquire),
    );

    // pstore-lite: with the linear map up, look for the previous boot's
    // record in the reserved region (a guest reset does not clear
    // RAM). A valid magic means the last boot panicked or oopsed; the
    // record is remembered for sysfs to publish as
    // /sys/fs/pstore/{console,dmesg}-ramoops-0 and the magic is cleared
    // so a clean next boot does not re-expose it.
    debug::pstore::early_scan();

    // x86_64: leave the .boot stack (limited by the LMA window, ~1MB) for a
    // 4MB heap-backed kernel stack. The whole init chain — including exec's
    // page-table phase with its nested spinlock/preempt frames — runs here;
    // on the boot stack it overflowed into the bootstrap page tables no
    // matter the size (observed with 16K/256K/992K), corrupting them with
    // stack data that the exec walk then read as PTEs.
    #[cfg(feature = "x86_64")]
    {
        const BOOT_KSTACK_SIZE: usize = 4 << 20;
        let kstack = alloc::vec![0u8; BOOT_KSTACK_SIZE].into_boxed_slice();
        let top = kstack.as_ptr() as usize + BOOT_KSTACK_SIZE;
        core::mem::forget(kstack); // live for the whole boot; freed never
        boot_edges::x86_boot_stack_switch(top);
    }

    // riscv64: no stack switch needed — continue on the .boot stack.
    #[cfg(not(feature = "x86_64"))]
    {
        crate::rust_main_tail();
    }
}

/// Mount the root filesystem according to the kernel command line
/// (OH Phase 1 prereq).
///
/// - `root=/dev/ram0` (or any ram/rd name): the initrd content, already
///   unpacked into the ramfs root, IS the root filesystem — no block
///   device is mounted. This is the modern Linux initramfs path (no
///   ramdisk block device involved).
/// - `root=/dev/vda`: mount ext4 from the boot virtio-blk disk (PCI
///   first, else MMIO — the disk the probe registers as vda).
/// - other `root=/dev/vdX`: only the first virtio-blk disk is I/O-wired
///   today; warn and fall back to the first-ext4 heuristic.
/// - anything else (PARTUUID=, unparsable): same fallback with a warning.
fn mount_root_filesystem() {
    if !crate::config::AUTO_MOUNT_EXT4 {
        return;
    }
    let root = cmdline::get_root_device();
    let dev_name = alloc::string::String::from(
        root.trim_start_matches("/dev/").trim_matches('/'),
    );

    // Ram-disk roots: initrd content is the root.
    let is_ram = dev_name == "ram0"
        || dev_name == "ram"
        || dev_name == "initrd"
        || dev_name.starts_with("ram")
        || dev_name.starts_with("rd");
    if is_ram {
        let ok = initrd::loaded();
        if ok {
            print_status("fs", "root=/dev/ram0 — initrd ramfs root", true);
        } else {
            print_status("fs", "root=/dev/ram0 but no initrd unpacked", false);
        }
        return;
    }

    // Name resolution (Linux semantics): root=/dev/vdX selects THAT disk.
    // vda resolves to the first PCI disk, or the MMIO boot disk when no
    // PCI virtio-blk was found; vdb..vdz resolve to the PCI slots.
    if let Some(disk) = drivers::virtio::get_pci_gen_disk_by_name(&dev_name) {
        // [done]: the selection record; the capacity is on the per-disk
        // "driver:" line and the mount verdict follows as its own
        // "ext4 mounted /" line (serial-clean: was a raw pr_info).
        print_status_ex(
            "fs",
            &format!("root {} -> {}", root, dev_name),
            None,
        );
        mount_ext4_root_from(disk);
        return;
    }

    // Unparsable root= (PARTUUID=, unknown name): first-ext4 fallback.
    print_status_ex(
        "fs",
        &format!("root {} -> boot-disk fallback", root),
        None,
    );
    mount_boot_disk_ext4();
}

/// Mount the boot disk's ext4 over `/` (vda selection: PCI virtio-blk
/// first, MMIO fallback), then rebuild the /proc and cgroup2 mounts the
/// ext4 root overlay shadowed (same sequence the pre-OH boot used).
fn mount_boot_disk_ext4() {
    let disk: Option<&'static drivers::blkdev::GenDisk> =
        drivers::virtio::get_pci_gen_disk().or_else(|| {
            // get_device() returns &'static VirtIOBlkDevice; the field
            // borrow is machine-long.
            drivers::virtio::get_device().map(|v| &v.disk)
        });
    let Some(disk) = disk else {
        // No block device at all (initrd-only run) — nothing to mount.
        return;
    };
    mount_ext4_root_from(disk);
}

/// Mount `disk`'s ext4 as THE root (full mount path with journal replay),
/// then rebuild the /proc and cgroup2 mounts the ext4 overlay shadowed.
fn mount_ext4_root_from(disk: &'static drivers::blkdev::GenDisk) {
    let mount_result = fs::ext4::mount_ext4(disk);
    let mount_point = crate::config::EXT4_MOUNT_POINT;
    print_status("fs", &format!("ext4 mounted {}", mount_point), mount_result.is_ok());
    if mount_result.is_err() {
        return;
    }
    if fs::ext4::get_ext4_fs().is_some() {
        // Build dentry tree for ext4 (overlays root)
        fs::vfs::vfs_mount(
            "/",
            fs::ext4::create_root_inode(),
            fs::mount::MntFlags::new(0),
        );
    }

    // Remount procfs after ext4 mount (ext4 overwrites the root directory).
    if crate::config::AUTO_MOUNT_PROCFS {
        let procfs_mount_result = fs::procfs::mount_procfs();
        print_status("fs", "procfs remounted /proc", procfs_mount_result.is_ok());
        if procfs_mount_result.is_ok() {
            fs::vfs::vfs_mount(
                "/proc",
                fs::procfs::create_root_inode(),
                fs::mount::MntFlags::new(0),
            );
        }
    }

    // Re-link cgroup2 after ext4 overlay (U1b, same defensive re-mount
    // as procfs above) — only when the boot pre-mount ran (`cgroup2pre`;
    // gdm bring-up r17b: reference kernels never mount cgroupfs, see the
    // boot-mount site above). Pre-lookup first: the boot-time mount
    // already populated the chain, but this re-mount must not fabricate
    // bare dentries if the overlay reset it.
    if crate::cmdline::has_param("cgroup2pre") {
        let _ = fs::vfs::path_lookup("/sys/fs/cgroup", 0);
        let _ = fs::cgroup::mount_cgroupfs("/sys/fs/cgroup");
    }
}

// Panic handler — uses debug::backtrace for all output
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    use core::fmt::Write;

    // pstore-lite: arm the capture sink FIRST — from here on, every
    // console byte the panic report prints is staged for the persistent
    // record (one relaxed load per byte on the disarmed path of every
    // other boot).
    crate::debug::pstore::arm_sink();
    // Reference panic(): mark the panic BEFORE stopping the other cpus —
    // the spinners (cpus stuck in RawSpinlock::lock with IF=0, which the
    // Stop IPI cannot reach) park themselves on this flag
    // (panic_smp_self_stop shape) instead of burning their cpus forever.
    crate::sync::spinlock::PANIC_IN_PROGRESS.store(true, core::sync::atomic::Ordering::Release);

    // Stop the other CPUs (Linux panic → smp_send_stop) — and do it
    // BEFORE THE FIRST REPORT BYTE. The header/loc/message writes used
    // to run through a deferred-flush writer so this IPI loop LOOKED
    // like "send first, print second" (the 93rd reorder) while the
    // staged bytes actually hit the UART mid-IPI and later — the other
    // CPUs' boot prints interleaved through the report header (observed
    // live on both drill arches: "Kernel panic - not s[y3n1cmidnrgi..."
    // against concurrent virtio boot lines). With the writer flushing
    // per line, the only clean order is: silence the machine, then
    // speak.
    {
        let me = arch::cpu_id() as usize;
        for cpu in 0..crate::config::MAX_CPUS {
            if cpu != me {
                arch::ipi::send_ipi_type(cpu, arch::ipi::IpiType::Stop);
            }
        }
    }

    let mut w = debug::backtrace::ConsoleWriter::new();

    // Header
    let _ = w.write_str("\n\nKernel panic - not syncing:\n\n");
    // Location FIRST: the compiler's precondition messages (e.g. the
    // read_volatile alignment check) are long enough to overrun the
    // console path mid-write — the location line was observed lost
    // ("...safetSstatus") which made every such panic un-symbolizable.
    // The location is the one irreplaceable datum; emit it before the
    // (possibly truncated) message.
    if let Some(loc) = info.location() {
        let ok = w.write_str("  Location: ").is_ok()
            && write!(w, "{}: {}\n", loc.file(), loc.line()).is_ok();
        if !ok {
            for &b in b"  Location: <lost; console path failed>\n" { crate::console::uart_putc_raw(b); }
        }
    } else {
        for &b in b"  Location: <none>\n" { crate::console::uart_putc_raw(b); }
    }
    let msg_ok = write!(w, "PANIC: {}\n", info.message()).is_ok();
    if !msg_ok {
        for &b in b"PANIC: <message lost; console path failed>\n" { crate::console::uart_putc_raw(b); }
    }

    // Separator
    let _ = w.write_str("\n---[ end Kernel panic - not syncing ]---\n\n");

    // (The smp_send_stop loop now runs at the very top of this handler —
    // before the first report byte; see the block comment there. The
    // 93rd-reorder rationale carries: a hang anywhere below can no
    // longer leave the machine zombie.)

    // Dump CSRs, registers, and stack trace via dfx
    debug::backtrace::dump_csrs();
    debug::backtrace::dump_regs_inline();
    // Interrupted-context RIP when the panic fired from an IRQ/softirq
    // (the x86 binder-空盒 lesson: a panic inside a watchdog/snapshot
    // helper printed a register window with no pc anywhere — the
    // report named nothing until gdb walked DWARF post-hoc). The
    // per-CPU last trap frame holds the interrupted context's pc;
    // symbolized here so the line self-names.
    if crate::interrupt::preempt::in_interrupt() {
        let cpu = arch::cpu_id() as usize;
        let pc = arch::trap::pt_regs_rip_for_cpu(cpu);
        let mut w = debug::backtrace::ConsoleWriter::new();
        use core::fmt::Write as _;
        #[cfg(feature = "riscv64")]
        let _ = write!(w, "INT-CTX epc: {:#x} {}\n", pc, debug::ksyms::format_symbol(pc));
        #[cfg(not(feature = "riscv64"))]
        let _ = write!(w, "INT-CTX RIP: {:#x} {}\n", pc, debug::ksyms::format_symbol(pc));
        // show_regs parity (the reference's die path): the interrupted
        // context's FULL register file, in the reference __show_regs layout —
        // every register, not a hand-picked subset. The panic path's own
        // save_regs block only carries callee-saved values; the caller-saved
        // set at the fault moment lives here.
        #[cfg(feature = "x86_64")]
        if let Some(r) = arch::trap::pt_regs_snapshot_for_cpu(cpu) {
            let _ = write!(
                w,
                "RAX: {:016x} RBX: {:016x} RCX: {:016x}\n\
                 RDX: {:016x} RSI: {:016x} RDI: {:016x}\n\
                 RBP: {:016x} R08: {:016x} R09: {:016x}\n\
                 R10: {:016x} R11: {:016x} R12: {:016x}\n\
                 R13: {:016x} R14: {:016x} R15: {:016x}\n\
                 ORIG_RAX: {:016x}\n",
                r.rax, r.rbx, r.rcx,
                r.rdx, r.rsi, r.rdi,
                r.rbp, r.r8, r.r9,
                r.r10, r.r11, r.r12,
                r.r13, r.r14, r.r15,
                r.orig_rax
            );
        }
    }
    debug::backtrace::dump_stack();

    // NOTE: no disk flush here. The old persistent_log_flush call is
    // gone by design: the panic may BE the storage stack, and a sync
    // that waits on a dead virtio queue would never reach the panic=
    // timeout. pstore (RAM) owns the panic record; /var/log/kmsg owns
    // steady state with a 30 s staleness bound.

    // pstore-lite: write the record (staged sink + console tail) into
    // the reserved RAM region — after the report, before the `panic=`
    // policy fires, so the reboot still finds the bytes in place.
    crate::debug::pstore::panic_capture(info);

    // What happens next is the `panic=` policy (the reference kernel):
    // halt by default, reboot after N seconds or immediately when the
    // command line asks for it.
    crate::panic_policy::apply();
}
