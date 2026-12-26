//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! Init process management module
//!
//!
//! The init process is the first userspace process after kernel boot, responsible for:
//! - Mounting the root filesystem
//! - Starting system services
//! - Running shell
//!
//! Zero-unsafe (mainline minimal-first collection, 2026-11-27): the
//! static-init-task storage family lives behind the audited edges in
//! kernel/src/unsafe.rs (INV-INIT-TASKSTORAGE-1).
#![forbid(unsafe_code)]
use crate::boot_edges::INIT_TASK_STORAGE;

use crate::fs::elf::{ElfLoader, ElfError, Elf64Ehdr};
use crate::fs::char_dev::CharDev;
use crate::fs::FdTable;
use crate::sched;
use crate::process::task::{Task, SchedPolicy};
use crate::println;
use crate::cmdline;
use alloc::vec::Vec;
use alloc::sync::Arc;

// The init task's static storage lives in the root audited unsafe file
// (crate::unsafe.rs, module boot_edges — INV-INIT-TASKSTORAGE-1); this
// module keeps only safe delegates.

/// E8-REPAR: address of the boot init task's static storage — the ONE
/// Task that lives outside the kernel linear map (Task::is_plausible_
/// task_ptr accepts exactly this address in addition to the linear-map
/// window, so the pointer screen needs no unmapped image-range holes).
#[inline]
pub fn init_task_storage_addr() -> usize {
    init_task_addr()
}

/// Initialize init process (PID 1)
///
///
/// # Features
/// 1. Create init process (PID 1)
/// 2. Load init program
/// 3. Set up standard file descriptors
/// 4. Add init process to scheduler
///
/// # Init selection (OH Phase 1 — mirrors Linux kernel_init())
///
/// Candidates are tried in order; the first one that loads and starts
/// becomes PID 1:
/// 1. `rdinit=` (initramfs init override, absolutized)
/// 2. `/init` — only when an initrd was unpacked into the rootfs
///    (Linux's `ramdisk_execute_command`)
/// 3. `init=` (absolutized; OH passes `init=init` → `/init`)
/// 4. `/sbin/init`, `/etc/init`, `/bin/init`, `/bin/sh`
///
/// # Note
/// - Init process is the ancestor of all userspace processes
/// - If init exits, kernel will panic
pub fn init() {
    let rootfs_first = crate::initrd::loaded();
    for init_path in init_candidates() {
        let program_data = load_init_program(&init_path, rootfs_first);
        if let Some(data) = program_data {
            if create_and_start_init_process(&data, &init_path, rootfs_first).is_some() {
                // Success: the two structured init lines (serial-clean:
                // used to live in main.rs after init() returned, with a
                // raw "init: trying <path>" printed above them; the
                // chosen path is now folded into the load line).
                crate::print_status(
                    "init",
                    &alloc::format!("ELF {} loaded", init_path),
                    true,
                );
                crate::print_status("init", "init task (PID 1) enqueued", true);
                return;
            }
            crate::print_status(
                "init",
                &alloc::format!("{} start failed", init_path),
                false,
            );
        } else {
            // Neutral [done]: the candidate list intentionally tries
            // several paths (Linux kernel_init semantics); a miss is
            // normal, not a boot failure (serial-clean: was a raw
            // println).
            crate::print_status_ex(
                "init",
                &alloc::format!("{} not found", init_path),
                None,
            );
        }
    }
    crate::print_status("init", "no init program loadable", false);
    halt();
}

/// Build the init candidate list (see `init()` for the ordering contract).
fn init_candidates() -> Vec<alloc::string::String> {
    use alloc::string::String;
    let mut candidates: Vec<String> = Vec::new();

    let mut push = |p: String, v: &mut Vec<String>| {
        if !v.contains(&p) {
            v.push(p);
        }
    };

    // 1. rdinit= (initramfs override).
    if let Some(rd) = cmdline::get_rdinit_program() {
        push(rd, &mut candidates);
    }
    // 2. /init — the initramfs init, only when an initrd was unpacked
    //    (Linux keeps ramdisk_execute_command NULL without an initrd).
    if crate::initrd::loaded() {
        push(String::from("/init"), &mut candidates);
    }
    // 3. init= (bare names resolve against /, e.g. OH's init=init).
    if let Some(init) = cmdline::get_param("init") {
        push(cmdline::absolutize_init_path(&init), &mut candidates);
    }
    // 4. Linux's default fallback chain.
    for def in ["/sbin/init", "/etc/init", "/bin/init", "/bin/sh"] {
        push(String::from(def), &mut candidates);
    }
    candidates
}

/// Load init program data
///
/// # Arguments
/// - `path`: init program path
/// - `rootfs_first`: try the ramfs rootfs before the ext4 disk (initrd
///   boot: the unpacked rootfs IS the root; a stray ext4 disk must not
///   shadow its init)
///
/// # Returns
/// - `Some(data)`: Program data
/// - `None`: Load failed
///
/// # Loading order
/// rootfs_first: rootfs → PCI ext4 → MMIO ext4
/// otherwise:    PCI ext4 → MMIO ext4 → rootfs (pre-OH behavior)
fn load_init_program(path: &str, rootfs_first: bool) -> Option<Vec<u8>> {
    let read_ext4 = |path: &str| -> Option<Vec<u8>> {
        // 1. PCI VirtIO block device's ext4 filesystem
        if let Some(disk) = crate::drivers::virtio::get_pci_gen_disk() {
            if let Some(data) = crate::fs::ext4::read_file(disk, path) {
                return Some(data);
            }
        }
        // 2. MMIO VirtIO block device's ext4 filesystem
        if let Some(virtio_dev) = crate::drivers::virtio::get_device() {
            // get_device() returns &'static VirtIOBlkDevice, so the disk
            // field borrow is machine-long.
            let disk: &'static crate::drivers::blkdev::GenDisk = &virtio_dev.disk;
            if let Some(data) = crate::fs::ext4::read_file(disk, path) {
                return Some(data);
            }
        }
        None
    };

    if rootfs_first {
        if let Some(data) = crate::fs::read_file_from_rootfs(path) {
            return Some(data);
        }
        read_ext4(path)
    } else {
        read_ext4(path).or_else(|| crate::fs::read_file_from_rootfs(path))
    }
}

/// Create and start init process
///
/// This function will:
/// 1. Create init process structure
/// 2. Load ELF program into memory
/// 3. Mark init process as user process
/// 4. Add to scheduler run queue
fn create_and_start_init_process(
    program_data: &[u8],
    init_path: &str,
    rootfs_first: bool,
) -> Option<*mut Task> {
    // INV-INIT-TASKSTORAGE-1 (through the audited edges): construct PID 1
    // in place on its static storage, then set it up through the single
    // deref edge — single-threaded early boot, pre-enqueue.
    let task_ptr = crate::boot_edges::init_task_ptr();

    // Create init task, PID is fixed to 1
    // Note: new_task_at already allocates kernel stack internally
    let _ = Task::new_task_at(task_ptr, 1, SchedPolicy::Normal); // boot init: 32MB heap, cannot fail meaningfully

    let task = crate::boot_edges::init_task_mut();

    task.set_parent(core::ptr::null_mut());

    // PID 1 is its own session and process-group leader (Linux init:
    // sid == pgid == 1). The boot task starts with pgid/sid zeroed,
    // which made getpgid(1) report 0 (LTP getpgid01).
    task.set_sid(1);
    task.set_pgid(1);

    // cgroup v2 (U1b): track PID 1 in the root cgroup so its (and its
    // children's) membership and memory usage are visible from
    // /sys/fs/cgroup from the first moment; systemd later moves itself
    // into /init.scope by writing cgroup.procs.
    crate::sched::cgroup::attach_init_to_root(task_ptr);

    // Create and initialize file descriptor table
    let fdtable = alloc::sync::Arc::new(FdTable::new());
    task.set_fdtable(Some(fdtable));

    // Create and initialize signal handling structure
    let signal_struct = alloc::sync::Arc::new(crate::signal::SignalStruct::new());
    task.signal = Some(signal_struct);

    // Create and initialize filesystem info (cwd, root, umask)
    let fs_struct = alloc::sync::Arc::new(crate::fs::FsStruct::new());
    task.set_fs(Some(fs_struct));

    // Initialize standard file descriptors
    // Note: FdTable has interior mutability, so &FdTable is sufficient
    if let Some(fdtable) = task.try_fdtable() {
        init_std_fds_for_task(fdtable);
    } else {
        return None;
    }

    // Load ELF program into memory and set up user context
    if let Err(e) = load_and_setup_elf(task, program_data, init_path, rootfs_first) {
        crate::print_status(
            "init",
            &alloc::format!("{} ELF load failed", init_path),
            false,
        );
        // Error detail (broken-boot diagnostic; not part of the
        // normal boot table).
        println!("init: ELF load failed err={:?} path={} len={} first8={:02x}{:02x}{:02x}{:02x}",
            e, init_path, program_data.len(),
            program_data.get(0).copied().unwrap_or(0),
            program_data.get(1).copied().unwrap_or(0),
            program_data.get(2).copied().unwrap_or(0),
            program_data.get(3).copied().unwrap_or(0));
        return None;
    }

    // R52: init stays TASK_NEW (from new_task_at) through hash-insert
    // until the enqueue's class insert flips it to RUNNING — same
    // discipline as fork/kthread. (The old explicit RUNNING write
    // here re-opened the wakeable-half-built-task window.)

    // Register init process in PID hash table (required for find_task_by_pid)
    crate::process::pid_hash::pid_hash_insert(task_ptr);

    // Add init process to run queue
    // R52: check the insert. INIT_TASK_STORAGE is a static (not heap)
    // and the pid is fixed — on refusal just fail boot; nothing to free.
    if !sched::sched::enqueue_task(crate::boot_edges::init_task_mut()) {
        println!("init: enqueue refused for pid 1 (R52 tripwire)");
        return None;
    }

    Some(task_ptr)
}

/// Load the init ELF image and set up the user context for PID 1.
///
/// This routes the kernel-started init through the SAME image loader as
/// execve (`do_execve_elf`). The old hand-rolled loader here ignored
/// PT_INTERP entirely: a dynamically linked init (e.g. `init=/bin/sh`
/// where sh is dash on an Ubuntu rootfs) was mapped like a static image —
/// no ld.so, no relocations — so _start's first PLT call jumped through
/// the file-initial GOT sentinel (-1; jalr clears bit 0 -> epc -2) and
/// PID 1 died with SIGSEGV on every boot. It also predated the exec-path
/// hardening: AT_PHDR pointed at the stack copy instead of the mapped
/// image (wrong load bias for PIE ld.so), the brk was never reset to the
/// new image, and the stack was a 1 MB island next to the image instead
/// of the Linux-style high stack.
///
/// `do_execve_elf` already handles all of that (interpreter load at
/// INTERP_BASE, AT_BASE/AT_PHDR/AT_ENTRY auxv, per-segment W^X, brk reset,
/// growable high stack, interpreter VMAs). What it cannot do for a task
/// that has never been scheduled is set up the first context-switch
/// entry: after it returns, the caller still has to point thread.ra at
/// ret_from_exception with thread.sp at the task's pt_regs so the first
/// __switch_to lands in user mode.
fn load_and_setup_elf(
    task: &mut Task,
    program_data: &[u8],
    init_path: &str,
    rootfs_first: bool,
) -> Result<(), ElfError> {
    use alloc::string::String;

    // Validate ELF format and pull the pieces do_execve_elf wants pre-parsed.
    ElfLoader::validate(program_data)?;
    let entry = ElfLoader::get_entry(program_data)?;
    let phdr_count = ElfLoader::get_program_headers(program_data)?;
    // SAFETY: program_data was validated by ElfLoader::validate above, so
    // from_bytes re-checks and returns a header view over the same buffer.
    let ehdr = Elf64Ehdr::from_bytes(program_data)
        .ok_or(ElfError::InvalidHeader)?;

    // A dynamic init MUST have its interpreter — never fall back to
    // running the image statically (that is the epc=-2 PID-1 crash).
    let interp_data: Option<Vec<u8>> = if let Some(interp_path) = ElfLoader::get_interpreter(program_data) {
        let interp_str = match core::str::from_utf8(interp_path) {
            Ok(s) => s,
            Err(_) => return Err(ElfError::InvalidHeader),
        };
        // The interpreter lives on the same filesystem as the init image.
        let mut data = load_init_program(interp_str, rootfs_first);
        let mut attempt = 1;
        while data.is_none() && attempt < 3 {
            data = load_init_program(interp_str, rootfs_first);
            attempt += 1;
        }
        match data {
            Some(d) => Some(d),
            None => {
                println!("init: interpreter read failed: {}", interp_str);
                return Err(ElfError::InvalidFormat);
            }
        }
    } else {
        None
    };

    // Same argv/envp the old inline stack builder provided.
    let argv: Vec<String> = alloc::vec![String::from(init_path)];
    let mut envp: Vec<String> = alloc::vec![
        String::from("PATH=/bin:/usr/bin:/sbin:/usr/sbin"),
        String::from("HOME=/root"),
        String::from("TERM=linux"),
        String::from("PS1=\x1b[1;32mroot\x1b[0m:\x1b[1;34m${PWD}\x1b[0m# "),
        String::from("ENV=/etc/mrshrc"),
    ];
    // OH bring-up (x86_64_virt image): init's environment is inherited
    // by every OH service (SetServiceEnv only ADDS cfg setenvs on top).
    // The display composer's vendor backend (libdisplay_composer_vendor)
    // needs libdrm.so, which this image ships only under
    // /sys_prod/robot/out/lib (the robot/ROS payload's lib tree) — not
    // in any ld-musl default directory. Handing init an LD_LIBRARY_PATH
    // that includes it lets the composer devhost resolve libdrm.so.
    if cmdline::get_param("ohos.boot.hardware").is_some() {
        // The image ships only /etc/ld-musl-aarch64.path, so the x86_64
        // ld-musl never reads a search-path file and falls back to bare
        // /lib:/usr/local/lib:/usr/lib — every OH directory (and the
        // robot payload's libdrm.so) would be unsearchable. Replicate
        // the full namespace dir list from the image's
        // /system/etc/ld-musl-namespace-x86_64.ini (default + ndk
        // namespaces; libffrt.so and libsync_fence.z.so, both needed by
        // librender_service.z.so, live ONLY in /system/lib64/ndk —
        // without it render_service and bootanimation exit 127 at
        // loader stage) plus the robot lib tree.
        //
        // ORDERING (eglCreateImageKHR hunt): the robot tree must come
        // AFTER every OH directory. /sys_prod/robot/out/lib carries a
        // Mesa 25.2.2 stack whose libEGL.so exports only eglCreateImage
        // (the KHR-suffixed entry points were dropped); when it sat
        // first, musl resolved librender_service_base.z.so's
        // DT_NEEDED libEGL.so to Mesa's build and the process died with
        // "Error relocating ... eglCreateImageKHR: symbol not found" —
        // both render_service and bootanimation. OH's own
        // /system/lib64/platformsdk/libEGL.so exports all 22 egl*
        // symbols rsb imports, so OH dirs must win every SONAME clash;
        // the robot tree stays on the list (last) for names only it
        // has (libdrm.so, libgallium-25.2.2.so, ...).
        envp.push(String::from(
            "LD_LIBRARY_PATH=/usr/system/lib64:/vendor/lib64:/vendor/lib64/chipsetsdk:/vendor/lib64/chipset-sdk:/vendor/lib64/passthrough:/vendor/lib64/passthrough/indirect:/usr/system/lib64/chipset-pub-sdk:/usr/system/lib64/chipset-sdk:/usr/system/lib64/platformsdk:/usr/system/lib64/module:/usr/system/lib64/module/data:/usr/system/lib64/module/multimedia:/usr/system/lib64/module/security:/usr/system/lib64/llndk:/usr/system/lib64/chipset-sdk-sp:/usr/system/lib64/ndk:/vendor/lib64/hw:/vendor/lib64/chipset-sdk-sp:/lib64/platformsdk:/lib64/chipset-pub-sdk:/lib64/chipsetsdk:/lib64/llndk:/lib64/chipset-sdk:/lib64/chipset-sdk-sp:/sys_prod/lib64:/sys_prod/robot/out/lib:/usr/system/lib:/usr/system/lib/ndk:/system/lib64:/system/lib64/chipset-pub-sdk:/system/lib64/chipset-sdk:/system/lib64/platformsdk:/system/lib64/module:/system/lib64/module/data:/system/lib64/module/multimedia:/system/lib64/module/security:/system/lib64/llndk:/system/lib64/chipset-sdk-sp:/system/lib64/ndk:/system/lib:/system/lib/ndk:/lib:/usr/local/lib:/usr/lib:/vendor/modem/modem_vendor/lib64:/chip_prod/lib64:/chip_prod/lib64/passthrough:/chip_prod/lib64/passthrough/indirect",
        ));
    }

    // do_execve_elf switches this hart's satp to the new (init) address
    // space; capture the kernel root so boot continues on the kernel page
    // table afterwards, exactly as before this call existed.
    let kernel_root_ppn = crate::arch::mm::mmu_init::root_page_table_ppn();

    // Pinned vm_file identities for the PID-1 segment VMAs (vm_file
    // semantics — same as sys_execve): best-effort VFS opens; a None
    // only drops the /proc/<pid>/maps path column.
    let init_file_arc = crate::fs::vfs::open_file_arc_nofd(init_path);
    let interp_file_arc = ElfLoader::get_interpreter(program_data)
        .and_then(|p| core::str::from_utf8(p).ok())
        .and_then(crate::fs::vfs::open_file_arc_nofd);

    // The task is the freshly built PID 1 (static storage, through the
    // audited edge); it is not runnable yet and nothing else holds a
    // borrow of it. do_execve_elf only needs it to carry a valid kernel
    // stack + pt_regs, both allocated by Task::new_task_at.
    // The loader takes the images in pieces (fs/file_image.rs); these two
    // come from the initial ramdisk, each read whole into one buffer.
    let program_image = crate::fs::file_image::FileImage::from_vec(program_data)
        .ok_or(ElfError::InvalidFormat)?;
    let interp_image = match interp_data.as_deref() {
        Some(d) => Some(
            crate::fs::file_image::FileImage::from_vec(d).ok_or(ElfError::InvalidFormat)?,
        ),
        None => None,
    };
    let result = crate::process::exec::do_execve_elf(
        task,
        &program_image,
        &argv,
        &envp,
        entry,
        phdr_count,
        &ehdr,
        init_path,
        interp_image.as_ref(),
        false,
        init_file_arc.as_ref(),
        interp_file_arc.as_ref(),
    );
    match result {
        Ok(()) => {}
        Err(e) => {
            println!("init: do_execve_elf failed: errno {} for {}", e, init_path);
            return Err(ElfError::InvalidFormat);
        }
    }

    // Restore the kernel page table on this hart (do_execve_elf left the
    // init mm active). ASID_KERNEL = 0. crate::mm::switch_address_space is
    // the audited safe wrapper (INV-MM-10 lives in mm/unsafe.rs).
    crate::mm::switch_address_space(kernel_root_ppn, 0);

    // First entry into user mode happens through ret_from_exception with
    // the frame do_execve_elf just wrote at the task's pt_regs.
    let child_regs = task.pt_regs();
    if child_regs.is_null() {
        return Err(ElfError::OutOfMemory);
    }
    extern "C" {
        /// riscv64 user-return trampoline; the x86_64 trap contract
        /// exposes the same behavior as ret_from_fork.
        #[cfg(feature = "riscv64")]
        fn ret_from_exception();
        #[cfg(feature = "x86_64")]
        fn ret_from_fork();
        /// aarch64 fork user-return trampoline (trap.S): schedule_tail
        /// then the user-exit loop into the seeded pt_regs frame.
        #[cfg(feature = "aarch64")]
        fn ret_from_fork();
    }
    // Kernel is linked at KERNEL_LINK_ADDR, so function pointers are
    // already virtual addresses.
    #[cfg(feature = "riscv64")]
    let entry = ret_from_exception as u64;
    #[cfg(feature = "x86_64")]
    let entry = ret_from_fork as u64;
    // (aarch64 previously fell through with the ELF `entry` PARAMETER
    // as the switch target — the first switch-in "returned" straight
    // into the user image at EL1.)
    #[cfg(feature = "aarch64")]
    let entry = ret_from_fork as u64;
    let thread = task.thread_mut();
    crate::process::thread_set_entry(thread, entry, child_regs as u64);

    Ok(())
}

/// Initialize standard file descriptors for task (stdin/stdout/stderr)
///
/// This function is public and can be reused by fork and other operations
pub fn init_std_fds_for_task(fdtable: &crate::fs::FdTable) {
    use crate::fs::char_dev::{CharDev, CharDevType, UART_OPS};
    use crate::fs::{File, FileFlags};
    use alloc::sync::Arc;

    // Create UART character device (use static to avoid dangling pointer)
    static UART_DEV: CharDev = CharDev::new(CharDevType::UartConsole, 0);

    // Create stdin (fd=0)
    let stdin = Arc::new(File::new(FileFlags::new(FileFlags::O_RDONLY)));
    stdin.set_ops(&UART_OPS);
    stdin.set_private_data(&UART_DEV as *const CharDev as *mut u8);

    // Create stdout (fd=1)
    let stdout = Arc::new(File::new(FileFlags::new(FileFlags::O_WRONLY)));
    stdout.set_ops(&UART_OPS);
    stdout.set_private_data(&UART_DEV as *const CharDev as *mut u8);

    // Create stderr (fd=2)
    let stderr = Arc::new(File::new(FileFlags::new(FileFlags::O_WRONLY)));
    stderr.set_ops(&UART_OPS);
    stderr.set_private_data(&UART_DEV as *const CharDev as *mut u8);

    // Install standard file descriptors
    let _ = fdtable.install_fd(0, stdin);
    let _ = fdtable.install_fd(1, stdout);
    let _ = fdtable.install_fd(2, stderr);
}

/// Halt the system
fn halt() -> ! {
    loop {
        crate::arch::cpu::wfi();
    }
}

// Repatriated from the root audited unsafe file (unsafe-home2): address-of
// only (INV-INIT-TASKSTORAGE-1 address arm carried; verbatim). The
// pub static mut INIT_TASK_STORAGE stays in the floor with its unsafe
// construction edges.
/// Address of the boot init task's static storage (E8-REPAR:
/// `Task::is_plausible_task_ptr` accepts exactly this address in
/// addition to the linear-map window, so the pointer screen needs no
/// unmapped image-range holes).
///
/// INV-INIT-TASKSTORAGE-1 (address arm): only the symbol's ADDRESS is
/// read — the storage may be uninitialized at call time; nothing is
/// loaded through the pointer.
pub fn init_task_addr() -> usize {
    // INV-INIT-TASKSTORAGE-1 (address arm) — address-of a static; no
    // memory at it is touched, so taking the address is safe.
    core::ptr::addr_of!(INIT_TASK_STORAGE) as usize
}
