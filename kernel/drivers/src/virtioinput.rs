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

use crate::hotpath::{EV_SYN, command, find_ecam_devices};



/// VirtIO Input device Vendor ID (Red Hat)
pub const VIRTIO_INPUT_PCI_VENDOR: u16 = 0x1AF4;

/// VirtIO Input device Device ID (0x1040 + 18 = 0x1052)
pub const VIRTIO_INPUT_PCI_DEVICE: u16 = 0x1052;

// ============================================================================
// VirtIO Input queue indices
// ============================================================================
/// Status queue (driver -> device)
pub const STATUS_QUEUE: u16 = 1;

// ============================================================================
// VirtIO Input configuration structures
// ============================================================================

// VirtioInputConfig — the definition moved to drivers/types.rs. This
// file never referenced it (it names the device's config space through
// the device's own fields), so there is no re-export.


// ============================================================================
// Configuration selectors
// ============================================================================

/// Unused configuration
pub const VIRTIO_INPUT_CFG_UNSET: u8 = 0x00;
/// ID serial number string
pub const VIRTIO_INPUT_CFG_ID_SERIAL: u8 = 0x02;
/// ID device IDs
pub const VIRTIO_INPUT_CFG_ID_DEVIDS: u8 = 0x03;
/// Property bitmap
pub const VIRTIO_INPUT_CFG_PROP_BITS: u8 = 0x10;

/// Probe VirtIO Input devices
pub fn probe_virtio_input_devices() -> Option<(VirtioInputDevice, Option<VirtioInputDevice>)> {
    let mut keyboard: Option<VirtioInputDevice> = None;
    let mut pointer: Option<VirtioInputDevice> = None;

    // Shared ECAM walker: 0x8000 stride per slot + all 8 functions (the
    // old 0x1000 stride hid every slot >= 4 — review BUG).
    for ecam_addr in find_ecam_devices(VIRTIO_INPUT_PCI_VENDOR, &[VIRTIO_INPUT_PCI_DEVICE]) {
        if let Ok(virtio_pci) = VirtIOPCI::new(ecam_addr) {
            if let Some(input_dev) = VirtioInputDevice::new(virtio_pci) {
                if input_dev.is_pointer() {
                    if pointer.is_none() {
                        pointer = Some(input_dev);
                    }
                } else {
                    if keyboard.is_none() {
                        keyboard = Some(input_dev);
                    }
                }
            }
        }

        // If both devices found, stop
        if keyboard.is_some() && pointer.is_some() {
            break;
        }
    }

    if keyboard.is_some() || pointer.is_some() {
        // Return (keyboard, pointer)
        Some((keyboard?, pointer))
    } else {
        None
    }
}

/// Probe single VirtIO Input device
pub fn probe_virtio_input() -> Option<VirtioInputDevice> {
    // Shared ECAM walker: 0x8000 stride per slot + all 8 functions (the
    // old 0x1000 stride hid every slot >= 4 — review BUG).
    for ecam_addr in find_ecam_devices(VIRTIO_INPUT_PCI_VENDOR, &[VIRTIO_INPUT_PCI_DEVICE]) {
        if let Ok(virtio_pci) = VirtIOPCI::new(ecam_addr) {
            return VirtioInputDevice::new(virtio_pci);
        }
    }

    None
}

// ════════════════ input::evdev ════════════════════════
// (was input/evdev.rs)
// evdev character device interface
//
// Provides compatible /dev/input/eventX device
//
// Linux-parity checklist (xf86-input-evdev / libevdev / evtest probe path):
// - EVIOCGVERSION / EVIOCGID / EVIOCGNAME(len) / EVIOCGPROP(len)
// - EVIOCGBIT(ev, len) from the virtio device's own capability bitmaps
// - EVIOCGABS(abs) from the virtio device's ABS_INFO config
// - EVIOCGRAB (exclusive access) / EVIOCGKEY / EVIOCGLED / EVIOCGSW
// - blocking read (sleep until an event arrives) and poll reporting POLLIN
// - 24-byte input_event passthrough including EV_SYN/SYN_REPORT packets
// ============================================================================
// evdev ioctl command decoding
// ============================================================================
