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

use crate::hotpath::{COUNT, DMA_BUF_IOCTL_SYNC, DRM_IOCTL_MODE_CREATE_DUMB, MAX_INITCALLS, TABLE, format};



/// Register a device probe row (the initcall-table write side). Rows
/// beyond the table capacity are dropped with a loud report — a silent
/// driver no-probe is the exact failure class this seam exists to make
/// visible.
pub fn register_initcall(row: DeviceInit) {
    let mut t = TABLE.lock();
    let i = COUNT.load(Ordering::Relaxed);
    if i >= MAX_INITCALLS {
        crate::pr_err!(
            "initcall: table full ({}), dropped probe '{}'",
            MAX_INITCALLS,
            row.name
        );
        return;
    }
    t[i] = Some(row);
    COUNT.store(i + 1, Ordering::Release);
}

/// The boot-report helper the framework's print sites use (keeps the
/// existing `print_status` strings identical to the named-call era).
pub fn level_summary(level: InitLevel) -> alloc::string::String {
    let n = COUNT.load(Ordering::Acquire);
    let mut parts: Vec<&'static str> = Vec::new();
    let table = TABLE.lock();
    for i in 0..n.min(MAX_INITCALLS) {
        let Some(row) = &table[i] else { continue };
        if row.level == level {
            parts.push(row.name);
        }
    }
    format!("{:?}[{}]", level, parts.len())
}

// ════════════════ drm ═════════════════════════════════
// (was drm/mod.rs)
// Minimal DRM/KMS character devices (/dev/dri/card0 + /dev/dri/renderD128)
//
// Implements just enough of the Linux DRM ioctl surface for the
// OpenHarmony display HDI stack:
//
// - composer (drivers/peripheral/display/composer): drmSetClientCap
//   (UNIVERSAL_PLANES + ATOMIC), drmSetMaster/drmIsMaster,
//   drmModeGetResources/Crtc/Encoder/Connector/Plane(+Properties),
//   drmModeCreatePropertyBlob, drmModeAddFB2/RmFB, drmPrimeFDToHandle,
//   GEM_CLOSE, drmModeAtomicCommit and drmWaitVBlank.
// - buffer allocator (drivers/peripheral/display/buffer on renderD128):
//   drmDropMaster, DRM_IOCTL_MODE_CREATE_DUMB / DESTROY_DUMB,
//   drmPrimeHandleToFD, plus mmap() and DMA_BUF_IOCTL_SYNC on the
//   exported prime fd.
//
// Scanout is backed by the virtio-gpu 2D device: every GEM object that
// an atomic commit puts on the primary plane gets its own virtio
// RESOURCE_CREATE_2D + ATTACH_BACKING; a flip is TRANSFER_TO_HOST_2D +
// (SET_SCANOUT when the resource changes) + RESOURCE_FLUSH.
//
// The DRM object model is fixed and tiny (one CRTC/encoder/connector/
// primary plane), mirroring how QEMU virtio-gpu presents itself. The
// plane exposes the rockchip-style "NAME"/"PLANE_MASK" enum/bitmask
// properties the OH composer matches planes with.
// ============================================================================
// Device numbers / nodes
// ============================================================================
