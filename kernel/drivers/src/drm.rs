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

use crate::pci::{ecam_base};
use crate::hotpath::{DEV_DRM_CARD0, DEV_DRM_RENDER, DRM_OPS, OBJ_CONNECTOR, OBJ_CRTC, OBJ_ENCODER, OBJ_PLANE, with_gpu_device};



/// Register the DRM character devices and create the /dev/dri nodes.
/// Called after the GPU framebuffer came up (the flip path needs the
/// virtio-gpu device).
pub fn init_drm() -> Result<(), ()> {
    crate::fs::hotpath::devfs::register_char_device(DEV_DRM_CARD0, &DRM_OPS)?;
    crate::fs::hotpath::devfs::register_char_device(DEV_DRM_RENDER, &DRM_OPS)?;

    crate::fs::hotpath::devfs::mkdir("dri")?;
    crate::fs::hotpath::devfs::mknod("dri/card0", DEV_DRM_CARD0, 0o666)?;
    crate::fs::hotpath::devfs::mknod("dri/renderD128", DEV_DRM_RENDER, 0o666)?;

    // DrmDisplay::SetDisplayPowerStatus opens /dev/graphics/fb0 and
    // FBIOBLANKs it; alias the existing fb0 node (the OH power-state
    // path reports NOT_SUPPORT when it is missing).
    crate::fs::hotpath::devfs::mkdir("graphics")?;
    crate::fs::hotpath::devfs::mknod("graphics/fb0", crate::fs::hotpath::DEV_FB0, 0o666)?;

    // sysfs class entries for the DRM nodes, rooted at the virtio-gpu
    // PCI function: /sys/class/drm/{card0,renderD128} +
    // /sys/dev/char/226:{0,128} + the PCI device dir libdrm's
    // drmGetDevice(fd) walk needs (see register_drm_device).
    let slot_name = gpu_pci_slot_name();
    crate::fs::hotpath::sysfs::register_drm_device(&slot_name);

    crate::pr_info!(
        "drm: /dev/dri/card0 + renderD128 registered (crtc={} conn={} enc={} plane={})",
        OBJ_CRTC,
        OBJ_CONNECTOR,
        OBJ_ENCODER,
        OBJ_PLANE
    );
    Ok(())
}

/// PCI_SLOT_NAME of the probed virtio-gpu function ("0000:00:0b.0"),
/// derived from the device's ECAM address. "0000:00:00.0" when the BDF
/// cannot be recovered (the sysfs tree still gets a consistent shape).
pub fn gpu_pci_slot_name() -> alloc::string::String {
    use core::fmt::Write as _;
    let bdf = crate::hotpath::with_gpu_device(|dev| {
        let off = dev.pci_ecam_addr().wrapping_sub(crate::pci::ecam_base());
        (
            ((off >> 20) & 0xff) as u8,
            ((off >> 15) & 0x1f) as u8,
            ((off >> 12) & 0x7) as u8,
        )
    });
    let mut s = alloc::string::String::new();
    let _ = match bdf {
        Some((bus, slot, func)) => write!(s, "0000:{:02x}:{:02x}.{}", bus, slot, func),
        None => write!(s, "0000:00:00.0"),
    };
    s
}
