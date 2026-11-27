//! Moved from kernel/core/src/drivers/hotpath.rs (p23 whole-subsystem
//! drivers shrink, drivers lane 2026-11-27). Banner sections and item
//! order follow the blueprint allocation table.

#![allow(unused_imports)]

use crate::types::*;
use crate::sync::types::{Spinlock, SpinlockIrqGuard};
use rux::net::types::SkBuff;
use crate::fs::types::{File, FileOps};
use crate::arch::mm::{PageTableEntry, map_user_page};
use crate::arch::mm::memory_layout::{PhysAddr as MmPhysAddr, VirtAddr as MmVirtAddr};
use crate::mm::hotpath::{PAGE_MASK, free_pages, get_zeroed_page};
use crate::mm::types::{GfpFlags, PAGE_SIZE, VmaFlags, VmaType};
use crate::fs::{hotpath::DEV_EVDEV_KEYBOARD, hotpath::DEV_EVDEV_POINTER, types::DevNo, hotpath::LOOP_MAJOR, hotpath::MISC_MAJOR};
use alloc::string::{String, ToString};
use alloc::boxed::Box;
use alloc::{format, vec};
use alloc::vec::Vec;
use alloc::collections::btree_map::BTreeMap;
use alloc::collections::vec_deque::VecDeque;
use alloc::alloc::Layout;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

use crate::hotpath::{MAX_PCI_BLK_DISKS, MAX_PENDING_IO_PCI, MAX_SG_SEGS_PER_CHAIN, PCI_BLK_COUNT, PCI_BLK_DEVICES, PCI_BLK_EXPECTED_USED_IDX, PCI_BLK_LOCKS, PCI_BLK_QSIZE, PCI_BLK_QUEUES, PCI_BLK_READY, PCI_BLK_UNKICKED, VIRTIO_BLK, VIRTIO_BLK_WAIT_QUEUE, blkdev_read, command, format, get_disk, get_expected_used_idx_at, get_pci_device_at, get_pci_device_queue_at, get_pci_device_queue_mut_at, increment_expected_used_idx_at, io_buf_alloc, io_buf_free, io_buf_init, offset, pci_blk_kick, pci_blk_lock, pci_blk_sg_limits, pci_pending_slot_reservable_len, pci_process_async_completions, pci_process_async_completions_slot, read_block_once, register_disk, req_type, status, virtio_blk_interrupt_handler, write_block_once};



/// Per-disk kick (rung4 prep move 2): resolves the disk's PCI slot from
/// its private data and doorbells that queue if quietly-submitted
/// chains are pending. Registered in VIRTIO_BLK_OPS.kick.
pub fn virtio_blk_kick_op(disk: &crate::types::GenDisk) {
    // The registered private data is the slot index as a raw pointer
    // (set_private_data(slot as *mut u8) — INV-BLKDEV-2/3).
    let slot = disk.private_data.map(|p| p as usize).unwrap_or(usize::MAX);
    pci_blk_kick(slot);
}

/// VirtIO block device operations
pub static VIRTIO_BLK_OPS: BlockDeviceOps = BlockDeviceOps {
    open: None,
    release: None,
    getgeo: None,
    kick: Some(virtio_blk_kick_op),
};

// Async I/O methods (added in a separate impl block)

/// Kick EVERY PCI virtio-blk disk with quietly-submitted chains. For
/// disk-agnostic recovery paths (batch drains, lost-completion
/// compensation) where the owning disk is not known; notify() on an idle
/// queue is a harmless MMIO write.
pub fn pci_blk_kick_all() {
    for slot in 0..MAX_PCI_BLK_DISKS {
        if PCI_BLK_UNKICKED[slot].swap(0, core::sync::atomic::Ordering::AcqRel) > 0 {
            if let Some(q) = get_pci_device_queue_at(slot) {
                q.notify();
            }
        }
    }
}

/// Submit an async data chain (read or write per `is_write`) on the PCI
/// VirtIO block device (no waiting). Single-segment form; see
/// `pci_submit_data_async_sg` for the scatter-gather form and the shared
/// design notes.
///
/// The DMA-stability contract (`data_ptr` valid until the completion
/// fires, unmodified for writes) is the registered-fn contract documented
/// at the blkdev edge (INV-BLKDEV-2) and on the segment form below.
pub fn pci_submit_data_async(
    disk: &crate::types::GenDisk,
    sector: u64,
    data_ptr: *mut u8,
    data_len: usize,
    is_write: bool,
    completion: &crate::fs::types::IoCompletion,
) -> Result<(), i32> {
    pci_submit_data_async_sg(
        disk,
        sector,
        &[crate::types::DmaSeg { ptr: data_ptr, len: data_len }],
        is_write,
        completion,
    )
}

/// Submit an async SCATTER-GATHER data chain on the PCI VirtIO block
/// device (no waiting) — the virtio-blk driver's `blk_rq_map_sg` shape:
/// ONE request header (one starting sector), N data descriptors forming
/// the request's scatter list, one response descriptor. The segments must
/// cover ONE device-contiguous sector range [sector, sector + total/512);
/// their MEMORY may be discontiguous (physically-separate buffers). This
/// is the blk-merge.c front/back-merge endpoint: a 1 MiB read fused from
/// four 256 KiB spans becomes one descriptor chain and one device round
/// trip instead of four serialized ones.
///
/// The direction parameterizes exactly three things: the request type
/// (T_IN/T_OUT), the data descriptors' F_WRITE bit (set for reads — the
/// device writes the buffers; clear for writes — the device READS the
/// buffers), and the pending's is_write trace bit. Everything else is
/// direction-neutral.
///
/// Walker compatibility is unchanged: an SG chain is still ONE chain —
/// one head descriptor, one submission ordinal, one pending-table entry,
/// one used-ring entry matched by head id. `n_descs` (N+2) is carried in
/// the pending so the window-overlap check and the descs_held budget see
/// the chain's real footprint.
///
/// The segments' DMA-stability contract (valid until the completion
/// fires, unmodified for writes) rides INV-BLKDEV-2 from the blkdev
/// registration edge.
pub fn pci_submit_data_async_sg(
    disk: &crate::types::GenDisk,
    sector: u64,
    segs: &[crate::types::DmaSeg],
    is_write: bool,
    completion: &crate::fs::types::IoCompletion,
) -> Result<(), i32> {


    // Route to the disk's own slot: register_pci_gen_disk stashes the
    // slot index in GenDisk.private_data.
    let slot = disk.private_data.map(|p| p as usize).unwrap_or(0);
    if slot >= MAX_PCI_BLK_DISKS
        || !PCI_BLK_READY[slot].load(core::sync::atomic::Ordering::Acquire)
    {
        return Err(-5); // EIO
    }
    if segs.is_empty() {
        return Err(-22); // EINVAL — caller must cap group size
    }
    {
        // Chain footprint vs the negotiated ring depth (header + data
        // + response). MAX_SG_SEGS_PER_CHAIN is the fusion lanes'
        // conservative default, not the device limit.
        let (seg_max, _) = pci_blk_sg_limits(slot);
        if segs.len() > seg_max {
            return Err(-22); // caller must split
        }
    }
    let mut data_len_total: usize = 0;
    for s in segs {
        if s.len == 0 || s.len % 512 != 0 {
            return Err(-22); // segments must be whole sectors
        }
        data_len_total = data_len_total.saturating_add(s.len);
    }

    // One 64-byte block carries header (offset 0) + response (offset 48) —
    // the same R17-C combined allocation the sync path uses. SUBMIT-2X:
    // popped from the per-CPU io_buf pool (no global-allocator lock on
    // the submit path).
    let io_buf = io_buf_alloc();
    if io_buf.is_null() {
        return Err(-12); // ENOMEM
    }
    let io_layout = alloc::alloc::Layout::from_size_align(64, 16).unwrap();
    // INV-SAFECALL: typed split+init of the pooled R17-C block.
    let (header_ptr, resp_ptr) = io_buf_init(
        io_buf,
        if is_write {
            req_type::VIRTIO_BLK_T_OUT
        } else {
            req_type::VIRTIO_BLK_T_IN
        },
        sector,
    );

    const VIRTQ_DESC_F_NEXT: u16 = 1;
    const VIRTQ_DESC_F_WRITE: u16 = 2;

    let header_phys = crate::arch::mm::virt_to_phys(
        crate::arch::mm::VirtAddr::new(header_ptr as u64),
    ).0;
    let resp_phys = crate::arch::mm::virt_to_phys(
        crate::arch::mm::VirtAddr::new(resp_ptr as u64),
    ).0;

    // Submission attempts. "Walker lag" (ordinal slot still occupied or
    // descriptor window overlapping a live entry) and a full in-flight
    // guard are both SOFT conditions: the completion walker retires
    // finished entries as soon as it runs, so the right response is to
    // drop every lock, kick + drain once, and try again — NOT to burn
    // descriptor windows or fail outright (the old design converted
    // Block-softirq starvation into permanent submission failure, and
    // the sync-read fallback storm that followed piled waiters onto the
    // sync wait queue). The steady state never enters the retry path.
    let mut submitted = false;
    // Safety kick deferred OUT of the BLK critical section: notify() is
    // an MMIO write (VM exit under KVM) and must never run under the
    // irqsave lock (the b125 wedge hunt — see PCI_BLK_LOCKS forensics).
    let mut kick_after_release = false;
    for _attempt in 0..3 {
        let mut lagging = false;
        {
            // The BLK lock is held across submit + pending-store so the
            // completion walker (Block softirq, same lock) can never
            // observe the used-ring advance before the pending entry is
            // published — the lost-completion race documented on the MMIO
            // path.
            let _guard = pci_blk_lock(slot);
            let _nest = VirtioLockNest::new();

            let virt_queue = match get_pci_device_queue_mut_at(slot, &_guard) {
                Some(q) => q,
                None => {
                    // io_buf is unreferenced; no chain was built for it.
                    io_buf_free(io_buf);
                    return Err(-5);
                }
            };
            let q = virt_queue.queue_size as u32;
            let n_descs = (segs.len() + 2) as u16;
            if q < n_descs as u32 {
                // Queue too small for this chain (never on QEMU's 256-deep
                // blk queues); caller falls back to per-span chains.
                io_buf_free(io_buf);
                return Err(-22);
            }

            // The whole chain occupies [head, head+n_descs) — one
            // free-running reservation (consecutive by construction under
            // the BLK lock).
            let header_desc_idx = match virt_queue.alloc_desc_run(n_descs) {
                Some(h) => h,
                None => {
                    // In-flight/held guard exhausted. Draining completions
                    // advances the used ring and lowers the guard, so
                    // retry after the drain below; the burned descriptor
                    // ids are harmless (free-running counter, nothing
                    // submitted through them).
                    lagging = true;
                    0
                }
            };

            if !lagging {
                // Ordinal slot BEFORE submit: every chain — async or
                // synchronous — takes one submission ordinal and
                // publishes at `ordinal % MAX_PENDING_IO_PCI`; the
                // walker's positional fast path expects it there.
                let prev_expected = get_expected_used_idx_at(slot);
                if !pci_pending_slot_reservable_len(
                    slot, q, prev_expected, header_desc_idx, n_descs,
                ) {
                    // Walker lag: retry after drain below.
                    lagging = true;
                } else {
                    virt_queue.set_desc(header_desc_idx, header_phys,
                        core::mem::size_of::<VirtIOBlkReqHeader>() as u32,
                        VIRTQ_DESC_F_NEXT, (header_desc_idx + 1) % virt_queue.queue_size);
                    // Data descriptors: one per segment. Direction: a
                    // WRITE's data descriptors have NO VIRTQ_DESC_F_WRITE —
                    // the device READS the buffers (they are the DMA
                    // source; the write-batch contract keeps them stable
                    // until completion).
                    for (i, seg) in segs.iter().enumerate() {
                        let di = (header_desc_idx + 1 + i as u16) % virt_queue.queue_size;
                        let next = (di + 1) % virt_queue.queue_size;
                        let seg_phys = crate::arch::mm::virt_to_phys(
                            crate::arch::mm::VirtAddr::new(seg.ptr as u64),
                        ).0;
                        virt_queue.set_desc(di, seg_phys, seg.len as u32,
                            if is_write { VIRTQ_DESC_F_NEXT } else { VIRTQ_DESC_F_WRITE | VIRTQ_DESC_F_NEXT },
                            next);
                    }
                    let resp_desc_idx = (header_desc_idx + 1 + segs.len() as u16) % virt_queue.queue_size;
                    virt_queue.set_desc(resp_desc_idx, resp_phys,
                        core::mem::size_of::<VirtIOBlkResp>() as u32,
                        VIRTQ_DESC_F_WRITE, 0);

                    // Batch submission discipline: publish quietly and
                    // count. Every notify is an MMIO trap (device
                    // emulation under TCG, ~hundreds of µs), so a
                    // 128-block read-ahead window kicks once
                    // (pci_blk_kick from the waiter) instead of 128
                    // times. The bound below is a safety kick: past it
                    // the virtqueue is nearly exhausted anyway and a
                    // lost waiter must never depend on someone else's
                    // kick. Deferred to after the lock release — the
                    // MMIO write never runs under the BLK lock.
                    virt_queue.submit_quiet(header_desc_idx);
                    // Keep the submission counter aligned with the used
                    // ring: the walker's positional fast path maps
                    // used-ring entry i to slot i % MAX_PENDING_IO_PCI.
                    increment_expected_used_idx_at(slot);
                    let unkicked = PCI_BLK_UNKICKED[slot].fetch_add(1, core::sync::atomic::Ordering::AcqRel) + 1;
                    if unkicked >= 32 {
                        PCI_BLK_UNKICKED[slot].store(0, core::sync::atomic::Ordering::Release);
                        kick_after_release = true;
                    }

                    // Publish the pending entry at its ordinal slot,
                    // carrying the chain's head descriptor id for
                    // device-truthed matching. The BLK lock is still
                    // held, so the completion walker (same lock) cannot
                    // observe the used-ring advance before this entry is
                    // visible — no matter how fast the device completes.
                    // SUBMIT-2X: that same BLK lock serializes every
                    // pending-table access, so the store itself needs no
                    // second table lock (was one of the 5 per-submit
                    // acquisitions).
                    // SAFETY: BLK lock held (the _guard above).
                    let table = rux::drivers::r#unsafe::pci_pending_table_mut(slot);
                    table[prev_expected as usize % MAX_PENDING_IO_PCI] = Some(PendingIo {
                        completion: completion as *const _ as *mut _,
                        resp_ptr: resp_ptr as *mut u8,
                        resp_layout: io_layout,
                        header_ptr: header_ptr as *mut u8,
                        header_layout: io_layout,
                        head_desc: header_desc_idx as u32,
                        ordinal: prev_expected,
                        timed_out: false,
                        // Zero-serve guard: the walker stamps this into the
                        // delivered completion; bread_wait verifies it. The
                        // FIRST segment's pointer is the group's token (the
                        // caller's expect-value is the fused range's first
                        // buffer).
                        data_ptr: segs[0].ptr as usize,
                        is_write,
                        // block:block_rq_complete geometry for the walker.
                        trace_dev: (((*disk).major << 20) | (*disk).first_minor) as u32,
                        trace_sector: sector,
                        trace_nr_sector: (data_len_total / 512) as u32,
                        n_descs,
                    });
                    // SG budget: the chain holds n_descs descriptors until
                    // the walker consumes its used-ring entry.
                    virt_queue.hold_descs(n_descs);

                    submitted = true;
                }
            }
        }

        if submitted {
            // Safety kick outside every virtio lock (see above).
            if kick_after_release {
                if let Some(q) = get_pci_device_queue_at(slot) {
                    q.notify();
                }
            }
            return Ok(());
        }
        if !lagging {
            break;
        }
        // Outside every virtio lock: kick the device and run the walker
        // once so finished entries retire and slots/windows free up.
        pci_blk_kick(slot);
        pci_process_async_completions_slot(slot);
    }

    // Still lagging after the retries — fail; the caller (bread_async)
    // falls back to a synchronous read, which is correct if slower.
    // No chain was ever built from io_buf (every attempt bailed before
    // submit), so it is dead from the device's point of view.
    io_buf_free(io_buf);
    Err(-5)
}

/// Static wrapper matching GenDisk's `async_read_fn` signature for the PCI
/// disk (INV-BLKDEV-2: called only for the registered PCI GenDisk; `buf`
/// stays a valid DMA target until the completion fires).
pub fn pci_async_read_fn(
    disk: &crate::types::GenDisk,
    sector: u64,
    buf: &mut [u8],
    completion: &crate::fs::types::IoCompletion,
) -> i32 {
    match pci_submit_data_async(disk, sector, buf.as_mut_ptr(), buf.len(), false, completion) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Submit an async write on the PCI VirtIO block device (no waiting) — the
/// plugged-write primitive's device side. Mirrors the async read end to end
/// (quiet submit, ordinal slot + descriptor-window reservation, pending
/// publish under the BLK lock); the only direction-specific deltas are in
/// `pci_submit_data_async` (T_OUT header, no F_WRITE on the data descriptor).
///
/// `buf` is the DMA SOURCE: it must remain valid and unmodified until the
/// completion fires. Callers that cannot promise that submit from a private
/// copy (bio's WriteBatch does).
///
/// The write's DMA-source stability contract rides INV-BLKDEV-2.
pub fn pci_submit_write_async(
    disk: &crate::types::GenDisk,
    sector: u64,
    buf: &[u8],
    completion: &crate::fs::types::IoCompletion,
) -> Result<(), i32> {
    pci_submit_data_async(disk, sector, buf.as_ptr() as *mut u8, buf.len(), true, completion)
}

/// Static wrapper matching GenDisk's `async_write_fn` signature for the PCI
/// disk (INV-BLKDEV-2: called only for the registered PCI GenDisk; `buf`
/// is a stable DMA source until the completion fires).
pub fn pci_async_write_fn(
    disk: &crate::types::GenDisk,
    sector: u64,
    buf: &[u8],
    completion: &crate::fs::types::IoCompletion,
) -> i32 {
    match pci_submit_write_async(disk, sector, buf, completion) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Static wrapper matching GenDisk's `async_read_sg_fn` signature: one
/// fused multi-segment READ chain covering the segments' contiguous
/// sector range (INV-BLKDEV-2: every segment stays a valid DMA target
/// until the completion fires).
pub fn pci_async_read_sg_fn(
    disk: &crate::types::GenDisk,
    sector: u64,
    segs: &[crate::types::DmaSeg],
    completion: &crate::fs::types::IoCompletion,
) -> i32 {
    match pci_submit_data_async_sg(disk, sector, segs, false, completion) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Static wrapper matching GenDisk's `async_write_sg_fn` signature: one
/// fused multi-segment WRITE chain (INV-BLKDEV-2: every segment is a DMA
/// source that must stay valid and unmodified until the completion
/// fires).
pub fn pci_async_write_sg_fn(
    disk: &crate::types::GenDisk,
    sector: u64,
    segs: &[crate::types::DmaSeg],
    completion: &crate::fs::types::IoCompletion,
) -> i32 {
    match pci_submit_data_async_sg(disk, sector, segs, true, completion) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Initialize VirtIO block device
///
/// # Parameters
/// - `base_addr`: MMIO base address (QEMU virt platform typically 0x10001000)
pub fn virtio_blk_init(base_addr: u64) -> Result<(), &'static str> {
    let mut device = VirtIOBlkDevice::new(base_addr);

    device.init()?;

    // Publish into the static slot; private_data receives the device's
    // own final static address (INV-SLOT-1/2 — OnceSlot owns the
    // publication protocol the hand-rolled static mut used to carry).
    VIRTIO_BLK.publish_with_addr(|addr| {
        device.disk.private_data = Some(addr as *mut u8);
        device
    });
    Ok(())
}

/// Register PCI VirtIO device
///
/// # Parameters
/// - `device`: PCI VirtIO device
pub fn register_pci_device(slot: usize, mut device: crate::types::VirtIOPCI) {
    if slot >= MAX_PCI_BLK_DISKS {
        return;
    }
    // Stamp the slot into the device: every I/O path reaches its queue,
    // lock, wait queue and pending table THROUGH this number.
    device.blk_slot = slot;
    // INV-SLOT-1/2: publish (Release) then the ready flag (SeqCst keeps
    // the probe's original ordering guarantee for the READY readers).
    PCI_BLK_DEVICES[slot].publish(device);
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    PCI_BLK_READY[slot].store(true, core::sync::atomic::Ordering::SeqCst);
}

/// Register slot `slot` as a live disk (called by the probe after the
/// GenDisk + sysfs registration, once per disk).
pub fn pci_blk_slot_online(slot: usize) {
    PCI_BLK_COUNT.fetch_max(slot + 1, core::sync::atomic::Ordering::AcqRel);
}

/// Is the PCI virtio-blk disk in `slot` ready for I/O?
pub fn pci_blk_slot_ready(slot: usize) -> bool {
    slot < MAX_PCI_BLK_DISKS && PCI_BLK_READY[slot].load(core::sync::atomic::Ordering::Acquire)
}

/// Get the BOOT PCI virtio-blk device (slot 0). Legacy single-disk
/// callers (flush, devfs presence checks) keep this view.
pub fn get_pci_device() -> Option<&'static crate::types::VirtIOPCI> {
    get_pci_device_at(0)
}

/// Set a slot's configured VirtQueue.
pub fn set_pci_device_queue(slot: usize, queue: VirtQueue) {
    if slot >= MAX_PCI_BLK_DISKS {
        return;
    }
    PCI_BLK_QSIZE[slot].store(queue.queue_size, core::sync::atomic::Ordering::Release);
    PCI_BLK_QUEUES[slot].publish(queue);
    // Initialize expected used.idx to 0 (new queue starts at 0)
    PCI_BLK_EXPECTED_USED_IDX[slot].store(0, core::sync::atomic::Ordering::Release);
}

/// Get reference to MMIO VirtIO block wait queue (for interrupt handler)
pub fn get_mmio_blk_wait_queue() -> &'static crate::process::types::WaitQueueHead {
    &VIRTIO_BLK_WAIT_QUEUE
}

/// Register PCI VirtIO device's GenDisk
///
/// Creates a GenDisk wrapper so ext4 driver can access PCI VirtIO device through standard block device interface
pub fn register_pci_gen_disk(slot: usize) {
    use alloc::boxed::Box;

    if slot >= MAX_PCI_BLK_DISKS {
        return;
    }

    // One GenDisk per PCI function. Majors are allocated 8+slot: the block
    // device manager keys disks by major alone, so every disk needs its
    // own. The slot index rides in GenDisk.private_data — request_fn and
    // async_read_fn route to the disk's own queue/lock/wait-queue/pending
    // table through it. (sysfs/devfs numbers stay Linux-shaped: the
    // virtio-blk major 254 with per-disk minors.)
    let mut disk = Box::new(GenDisk::new(
        "pci-virtblk",
        8 + slot as u32, // major number (unique per disk in the manager)
        1,               // minors
        512,             // block size
        Some(&VIRTIO_BLK_OPS), // rung4 prep move 2: the ops table carries
                               // the kick so the block layer's drains
                               // never name this driver.
    ));
    disk.set_private_data(slot as *mut u8);

    // Read device capacity from this slot's function.
    if let Some(pci_dev) = get_pci_device_at(slot) {
        let device_cfg_addr = if pci_dev.device_cfg_bar != 0 {
            pci_dev.device_cfg_bar
        } else {
            pci_dev.common_cfg_bar + 0x2000
        };
        // INV-MMIO-1..3: the device-config region for this function
        // (dedicated BAR, or common-cfg + 0x2000 per the fallback above).
        let capacity_sectors =
            crate::safety::mmio::MmioRegion::new(device_cfg_addr as usize, 8).read_u64(0);
        disk.set_capacity(capacity_sectors as u64);
    }

    // Set request handler function
    disk.set_request_fn(pci_virtio_handle_request);
    // Async read path: without this, bio::bread_async failed with ENXIO
    // on the root disk and ext4 read-ahead was silently disabled there
    // (every page miss = one synchronous virtio round trip).
    disk.set_async_read_fn(pci_async_read_fn);
    // Async write path (the plugged-write primitive): without it,
    // bio's WriteBatch falls back to serialized synchronous writes —
    // correct, but the fsync flush wall stays.
    disk.set_async_write_fn(pci_async_write_fn);
    // Scatter-gather forms (the blk-merge front/back-merge endpoint):
    // one fused chain per group of device-adjacent spans. Without them
    // the batch layers fall back to one chain per span (the pre-fusion
    // shape).
    disk.set_async_read_sg_fn(pci_async_read_sg_fn);
    disk.set_async_write_sg_fn(pci_async_write_sg_fn);

    // Register to block device manager
    let _ = crate::hotpath::register_disk(disk);
    pci_blk_slot_online(slot);
}

/// PCI VirtIO block device request handler — the registered
/// `request_fn` for every PCI virtio-blk disk (INV-BLKDEV-2/3: called
/// only for disks registered by register_pci_gen_disk, whose
/// private_data is the slot index).
pub fn pci_virtio_handle_request(req: &mut Request) {
    use crate::types::ReqCmd;

    // Route to the OWNING disk: GenDisk.private_data carries the slot.
    let slot = req.device.private_data.map(|p| p as usize).unwrap_or(0);

    // Check if device is ready (use SeqCst for strongest memory visibility)
    if slot >= MAX_PCI_BLK_DISKS || !PCI_BLK_READY[slot].load(core::sync::atomic::Ordering::SeqCst) {
        crate::pr_err!("virtio: PCI device not ready");
        req.error.store(-6, core::sync::atomic::Ordering::Release);
        return;
    }

    // Get PCI device
    let pci_dev = match get_pci_device_at(slot) {
        Some(dev) => dev,
        None => {
            crate::pr_err!("virtio: No PCI device for request");
            req.error.store(-6, core::sync::atomic::Ordering::Release);
            return;
        }
    };

    // Execute operation based on command type
    let result = match req.cmd_type {
        ReqCmd::Read => {
            // Read block
            pci_virtio_read_block(pci_dev, req.sector, &mut req.buffer)
        }
        ReqCmd::Write => {
            // Write block
            pci_virtio_write_block(pci_dev, req.sector, &req.buffer)
        }
        ReqCmd::Flush => {
            // Flush operation (return success for now)
            Ok(())
        }
    };

    // Record the device status (R9-4: blkdev_read/write check it — the
    // PCI path previously swallowed errors entirely).
    match result {
        Ok(()) => req.error.store(0, core::sync::atomic::Ordering::Release),
        Err(err) => req.error.store(err, core::sync::atomic::Ordering::Release),
    }
}

/// Read block using PCI VirtIO device
pub fn pci_virtio_read_block(
    pci_dev: &crate::types::VirtIOPCI,
    sector: u64,
    buf: &mut [u8],
) -> Result<(), i32> {
    // PCI lock is now managed inside read_block_once()
    use read_block_using_configured_queue;

    match read_block_using_configured_queue(pci_dev, sector, buf) {
        Ok(_) => Ok(()),
        Err(_) => Err(-5),  // EIO
    }
}

/// Write block using PCI VirtIO device
pub fn pci_virtio_write_block(
    pci_dev: &crate::types::VirtIOPCI,
    sector: u64,
    buf: &[u8],
) -> Result<(), i32> {
    // PCI lock is now managed inside write_block_once()
    use write_block_using_configured_queue;

    match write_block_using_configured_queue(pci_dev, sector, buf) {
        Ok(_) => Ok(()),
        Err(_) => Err(-5),  // EIO
    }
}

/// Get the BOOT PCI VirtIO GenDisk (slot 0, major 8).
pub fn get_pci_gen_disk() -> Option<&'static GenDisk> {
    get_pci_gen_disk_at(0)
}

/// Get the PCI VirtIO GenDisk in `slot` (major 8 + slot).
pub fn get_pci_gen_disk_at(slot: usize) -> Option<&'static GenDisk> {
    if slot >= MAX_PCI_BLK_DISKS || !pci_blk_slot_ready(slot) {
        return None;
    }
    // SAFETY: get_disk returns a valid raw pointer to a registered GenDisk.
    crate::hotpath::get_disk(8 + slot as u32).map(|ptr| rux::drivers::r#unsafe::gen_disk_ref(ptr))
}

/// Resolve a vdX disk NAME to its GenDisk ("vdb" -> slot 1). Returns None
/// for non-vdX names or slots with no registered disk.
pub fn get_pci_gen_disk_by_name(name: &str) -> Option<&'static GenDisk> {
    let b = name.as_bytes();
    if b.len() != 3 || b[0] != b'v' || b[1] != b'd' || !b[2].is_ascii_lowercase() {
        return None;
    }
    get_pci_gen_disk_at((b[2] - b'a') as usize)
}

/// Enable VirtIO-Blk device interrupt
///
/// # Parameters
/// - `base_addr`: VirtIO device's MMIO base address
///
/// # Notes
/// Calculates corresponding IRQ number based on MMIO base address and enables it
pub fn virtio_blk_enable_device_interrupt(base_addr: u64) {
    // QEMU RISC-V virt platform:
    // - VirtIO devices start at 0x10001000
    // - Each device occupies 0x1000 bytes
    // - IRQ starts at 1, one IRQ per device
    const VIRTIO_MMIO_BASE: u64 =
        crate::arch::mm::memory_layout::mmio_alias(0x10001000);
    const VIRTIO_MMIO_SIZE: u64 = 0x1000;

    let slot = ((base_addr - VIRTIO_MMIO_BASE) / VIRTIO_MMIO_SIZE) as u32;
    let irq = (slot + 1) as u32;  // IRQ 1-8 correspond to slot 0-7

    // Structured line (serial-clean): the raw "virtio-blk: Registering
    // IRQ…" pr_info polluted the boot table on virtio-mmio boots.
    crate::print_status(
        "driver",
        &alloc::format!("virtio-blk MMIO vda IRQ {}", irq),
        true,
    );

    // Register handler via IRQ framework (unmasks automatically).
    // RT-plan R5: IRQF_NO_THREAD — the block completion queue opts out
    // of forced threading (every qd1 completion would pay the thread
    // wake on its critical path; the x86_64 MSI-X twin carries the
    // measured -28% 4k randwrite trade, run/RT-R5.md). `irqthread=all`
    // overrides opt-outs for measurement.
    crate::interrupt::request_irq(
        irq,
        virtio_blk_interrupt_handler,
        crate::interrupt::irqdesc::IRQF_NO_THREAD,
        "virtio-blk",
        base_addr as usize,
    ).ok();

    // (round-5: the device's `irq` field was written here once and
    // never read anywhere — dead store on a dead field, both deleted.)
}

// ════════════════ virtio::queue ═══════════════════════
// (was virtio/queue.rs)
// VirtIO virtual queue
//
// Queue implementation fully compliant with VirtIO specification


// ---- Safe used-ring / response readers (safe-call discipline,
// INV-SAFECALL-1..3): the ONE audited volatile edge per shape; every
// poll loop and forensic printer in the virtio stack calls these. ----

/// Read block device using configured VirtQueue
///
/// # Parameters
/// - `pci_dev`: VirtIO PCI device
/// - `sector`: Starting sector number
/// - `buf`: Data buffer
///
/// # Returns
/// Returns bytes read on success, error code on failure
pub fn read_block_using_configured_queue(
    pci_dev: &VirtIOPCI,
    sector: u64,
    buf: &mut [u8]
) -> Result<usize, &'static str> {
    let slot = pci_dev.blk_slot;
    // Add retry mechanism to resolve VirtIO block device random timeout issues
    const MAX_RETRIES: usize = 5;
    let mut retries = 0;

    loop {
        match read_block_once(pci_dev, sector, buf) {
            Ok(size) => {
                return Ok(size);
            }
            Err(e) => {
                retries += 1;
                if retries >= MAX_RETRIES {
                    return Err(e);
                }
                // Drain completions first (process context, no virtio lock
                // held — VIRTIO-WQ-1 safe): retires finished pendings so
                // ordinal slots and descriptor windows free up before the
                // retry, turning "table lag" and in-flight-guard rejections
                // into one-shot retry conditions instead of a 5-attempt
                // failure.
                crate::hotpath::pci_blk_kick(slot);
                crate::hotpath::pci_process_async_completions();
                // Short delay before retry
                for _ in 0..10000 {
                    core::hint::spin_loop();
                }
            }
        }
    }
}

/// # Write block using pre-configured VirtQueue (for PCI VirtIO)
///
/// # Returns
/// Returns bytes written on success, error code on failure
pub fn write_block_using_configured_queue(
    pci_dev: &VirtIOPCI,
    sector: u64,
    buf: &[u8]
) -> Result<usize, &'static str> {
    let slot = pci_dev.blk_slot;
    // Add retry mechanism to resolve VirtIO block device random timeout issues
    const MAX_RETRIES: usize = 5;
    let mut retries = 0;

    loop {
        match write_block_once(pci_dev, sector, buf) {
            Ok(size) => {
                return Ok(size);
            }
            Err(e) => {
                retries += 1;
                if retries >= MAX_RETRIES {
                    return Err(e);
                }
                // Drain completions before retrying (see the read path).
                crate::hotpath::pci_blk_kick(slot);
                crate::hotpath::pci_process_async_completions();
                // Short delay before retry
                for _ in 0..10000 {
                    core::hint::spin_loop();
                }
            }
        }
    }
}
