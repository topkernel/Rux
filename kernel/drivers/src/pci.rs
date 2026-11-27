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

use crate::drm::{init_drm};
use crate::hotpath::{PCIE_ECAM_SIZE, VIRTIO_BLK, VIRTIO_NET, status, vendor, virtio_device};
#[cfg(feature = "riscv64")]
use crate::hotpath::RISCV_PCIE_ECAM_BASE;



/// PCI status register bits
pub mod pci_status {
    pub const CAPABILITIES_LIST: u16 = 0x0010;
    pub const IRQ_STATUS: u16 = 0x0008;
    pub const CAPABILITIES_LIST_66MHZ: u16 = 0x0200;
    pub const FAST_BACK_TO_BACK: u16 = 0x0080;
    pub const DEVSEL_TIMING: u16 = 0x0600;
}

/// Scan the PCIe ECAM space and return the ECAM address of every function
/// whose vendor matches `vendor` and whose device id is in `device_ids`.
///
/// ECAM layout: addr = ECAM | bus<<20 | dev<<15 | fn<<12, so the per-slot
/// stride is 0x8000 and each slot carries 8 functions. The driver-local
/// scans previously walked the space with a bare 0x1000 stride — they read
/// the FUNCTION bits as device numbers, hiding every slot >= 4 (review
/// BUG "PCI 探测步长 0x1000 错"). All probe paths now share this helper.
///
/// Buses 0..8 are covered (bounded by the kernel's 8MB ECAM mapping):
/// boot devices live on bus 0, while devices hot-added behind a
/// pcie-root-port (U4 rescan) land on bus 1+. Absent functions read
/// vendor 0xFFFF and are skipped.

/// The arch ECAM base the walker uses (riscv64 virt: 0x30000000; x86_64
/// q35 MMCONFIG: 0xb0000000). Exposed for BDF derivations from a
/// function's config-space address (see drm::init_drm).
pub fn ecam_base() -> u64 {
    crate::arch::mm::memory_layout::PCIE_ECAM_BASE
}

/// Enumerate VirtIO devices on PCI bus
///
/// # Returns
/// Number of VirtIO devices found
pub fn enumerate_virtio_devices() -> usize {
    #[cfg(feature = "riscv64")]
    {
        let mut device_count = 0;

        // RISC-V: Scan PCIe ECAM space. ECAM layout is
        //   addr = ECAM | bus << 20 | dev << 15 | fn << 12
        // so the stride must be 0x8000 (per device) and all 8 functions
        // of each slot must be probed — the old 0x1000 stride scanned the
        // FUNCTION bits as device numbers, hiding every device at slot >= 4
        // and reporting slots 8x too large (review DRIV NEW-1).
        const MAX_SLOTS: u8 = 32;
        const FUNCTIONS_PER_SLOT: u64 = 8;

        for slot in 0..MAX_SLOTS {
            for func in 0..FUNCTIONS_PER_SLOT {
                let ecam_addr = RISCV_PCIE_ECAM_BASE
                    + (slot as u64 * 0x8000)
                    + (func * PCIE_ECAM_SIZE);
                let config = PCIConfig::new_at_ecam(ecam_addr);

                let vendor_id = config.vendor_id();
                let device_id = config.device_id();

                // Check if device exists
                if vendor_id == 0xFFFF {
                    continue;
                }

                // Check if VirtIO device (Red Hat)
                if vendor_id == vendor::RED_HAT {
                    // Identify VirtIO device type
                    match device_id {
                        virtio_device::VIRTIO_BLK
                        | virtio_device::VIRTIO_BLK_MODERN
                        | virtio_device::VIRTIO_NET
                        | virtio_device::VIRTIO_NET_MODERN
                        | virtio_device::VIRTIO_GPU
                        | virtio_device::VIRTIO_INPUT => {
                            device_count += 1;
                        }
                        _ => {}
                    }
                }
            }
        }

        device_count
    }

    #[cfg(not(feature = "riscv64"))]
    {
        0
    }
}

// ════════════════ virtio ══════════════════════════════
// (was virtio/mod.rs)
// VirtIO block device driver
// SAFETY: VirtIOBlkDevice is only accessed from kernel context; internal Spinlocks
// serialize all mutable access to shared fields.
