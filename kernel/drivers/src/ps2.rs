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

use crate::hotpath::{command, status};



/// PS/2 data port
pub const PS2_DATA_PORT: u16 = 0x60;
/// PS/2 command/status port
pub const PS2_CMD_PORT: u16 = 0x64;

// ============================================================================
// PS/2 keyboard scancodes (Set 1)
// ============================================================================

/// Global PS/2 keyboard instance
pub static mut PS2_KEYBOARD: PS2Keyboard = PS2Keyboard::new();

// ============================================================================
// PS/2 mouse driver
// ============================================================================

/// Mouse packet flags
pub mod mouse_flags {
    pub const LEFT_BUTTON: u8 = 0x01;
    pub const RIGHT_BUTTON: u8 = 0x02;
    pub const MIDDLE_BUTTON: u8 = 0x04;
    pub const ALWAYS_SET: u8 = 0x08;
    pub const X_SIGN: u8 = 0x10;
    pub const Y_SIGN: u8 = 0x20;
    pub const X_OVERFLOW: u8 = 0x40;
    pub const Y_OVERFLOW: u8 = 0x80;
}

/// Global PS/2 mouse instance
pub static mut PS2_MOUSE: PS2Mouse = PS2Mouse::new();

// ============================================================================
// Initialization functions
// ============================================================================
