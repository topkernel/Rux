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

use crate::hotpath::{DEV_COUNT, INTERRUPT_ACK, INTERRUPT_STATUS, dev_flags, get_device_base_addr, publish_eth0, status};



/// Unregister network device
///
/// # Parameters
/// - `device`: Device to unregister
pub fn unregister_netdevice(device: &mut NetDevice) {
    // Remove from global list
    // Simplified implementation: just mark device
    device.flags &= !dev_flags::IFF_UP;
}

/// Find network device by index
///
/// # Parameters
/// - `ifindex`: Device index
///
/// # Returns
/// Found device, or None if not found
pub fn get_netdevice_by_index(ifindex: u32) -> Option<&'static mut NetDevice> {
    // Simplified implementation: currently only supports finding loopback device
    // Full implementation needs to maintain device list
    if ifindex == 0 {
        crate::api::drivers::get_loopback_device()
    } else {
        None
    }
}

/// Find network device by name
///
/// # Parameters
/// - `name`: Device name
///
/// # Returns
/// Found device, or None if not found
pub fn get_netdevice_by_name(name: &str) -> Option<&'static mut NetDevice> {
    // Simplified implementation: currently only supports finding loopback device
    // Full implementation needs to maintain device list
    if name == "lo" {
        crate::api::drivers::get_loopback_device()
    } else {
        None
    }
}

/// Get total network device count
pub fn get_netdevice_count() -> usize {
    *DEV_COUNT.lock()
}

// ════════════════ net::virtio_net ═════════════════════
// (was net/virtio_net.rs)
// VirtIO network device driver
// SAFETY: All shared state is protected by Spinlocks (irqsave where needed),
// ensuring no data races across threads/CPUs.

/// Initialize VirtIO network device
///
/// # Parameters
/// - `base_addr`: MMIO base address (QEMU virt platform typically 0x10001000)
pub fn virtio_net_init(base_addr: u64) -> Result<(), &'static str> {
    // Called once during kernel init (INV-SLOT-1/2).
    let mut device = VirtIONetDevice::new(base_addr);
    device.init()?;
    publish_eth0(device);
    Ok(())
}

/// VirtIO-Net interrupt handler (top half)
///
/// Called when VirtIO-Net device generates interrupt.
/// Only acknowledges the interrupt and defers packet processing
/// to NetRx softirq bottom half.
/// Registered via request_irq. EOI is done by the IRQ framework.
pub fn virtio_net_interrupt_handler(_irq: u32, _dev_id: usize) -> crate::interrupt::IrqReturn {
    // Get device base address
    let base_addr = match get_device_base_addr() {
        Some(addr) => addr,
        None => return crate::interrupt::IrqReturn::None,
    };

    // INV-MMIO-1..3: the device's register window (same mapping the
    // init path proved), register offsets per VirtIO spec.
    let mmio = crate::safety::mmio::MmioRegion::new(base_addr as usize, 0x120);
    // Read interrupt status (INTERRUPT_STATUS at 0x60)
    let irq_status = mmio.read_u32(0x60);
    if irq_status != 0 {
        // Clear interrupt (INTERRUPT_ACK at 0x64)
        mmio.write_u32(0x64, irq_status);

        // Defer packet processing to NetRx softirq bottom half
        crate::interrupt::softirq::raise_softirq_irqoff(
            crate::interrupt::softirq::SoftirqIndex::NetRx as usize,
        );
        return crate::interrupt::IrqReturn::Handled;
    }
    crate::interrupt::IrqReturn::None
}

/// NetRx softirq handler (bottom half).
///
/// Processes received network packets deferred from the interrupt handler.
/// Runs in softirq context (at `irq_exit` time or from ksoftirqd).
pub fn net_rx_softirq_handler(_vec: usize) {
    crate::api::net::ethernet_poll();
}

/// Enable VirtIO-Net device interrupt
///
/// Registers the handler via request_irq.
pub fn virtio_net_enable_device_interrupt(base_addr: u64) {
    const VIRTIO_MMIO_BASE: u64 =
        crate::arch::mm::memory_layout::mmio_alias(0x10001000);
    const VIRTIO_MMIO_SIZE: u64 = 0x1000;

    let slot = ((base_addr - VIRTIO_MMIO_BASE) / VIRTIO_MMIO_SIZE) as u32;
    let irq = (slot + 1) as u32;  // IRQ 1-8

    crate::pr_info!("virtio-net: Registering IRQ {} for device at 0x{:x} (slot {})", irq, base_addr, slot);

    // Register handler via IRQ framework (unmasks automatically)
    crate::interrupt::request_irq(
        irq,
        virtio_net_interrupt_handler,
        0,
        "virtio-net",
        base_addr as usize,
    ).ok();
}

// ============================================================================
// PCI transport (virtio-net-pci)
//
// The MMIO `init()` path drives the virtio-mmio register block (riscv64
// QEMU virt). This path drives the same VirtIO 1.0 state machine through
// the PCI common config parsed by VirtIOPCI — on x86_64/q35 the firmware
// (SeaBIOS) has already assigned the BARs, exactly like the virtio-blk PCI
// path. Queue roles follow the single queue pair the driver negotiates:
// queue 0 = receiveq1, queue 1 = transmitq1 (virtio spec 5.1.3).
// ============================================================================
