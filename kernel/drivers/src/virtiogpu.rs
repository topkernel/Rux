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

use crate::hotpath::{find_ecam_devices, vendor, virtio_device};


/// VirtIO-GPU vendor ID (Red Hat)
pub const VIRTIO_GPU_PCI_VENDOR: u16 = 0x1AF4;
pub const CURSOR_QUEUE: u16 = 1; // Cursor queue

/// Probe VirtIO-GPU device
pub fn probe_virtio_gpu() -> Option<VirtioGpuDevice> {
    // Shared ECAM walker: 0x8000 stride per slot + all 8 functions (the
    // old 0x1000 stride hid every slot >= 4 — review BUG).
    for ecam_addr in find_ecam_devices(VIRTIO_GPU_PCI_VENDOR, &[virtio_device::VIRTIO_GPU]) {
        let virtio_pci = VirtIOPCI::new(ecam_addr).ok()?;
        return VirtioGpuDevice::new(virtio_pci);
    }

    None
}

// ════════════════ input ═══════════════════════════════
// (was input/mod.rs)
// Input subsystem
//
// Provides unified input device interface, including:
// - VirtIO Input driver (main input device for RISC-V)
// - PS/2 driver (x86 compatible, not available on RISC-V)
// - evdev character device interface
// - Input event definitions
// Re-export common types

// ============================================================================
// Global input devices
// ============================================================================
