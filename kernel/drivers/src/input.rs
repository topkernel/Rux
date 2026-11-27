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

use crate::hotpath::{INPUT_KEYBOARD, INPUT_POINTER};



/// Get keyboard event (legacy interface compatibility)
pub fn get_keyboard_event() -> Option<InputEvent> {
    if let Some(ref mut kb) = *INPUT_KEYBOARD.lock_irqsave() {
        kb.read_event()
    } else {
        None
    }
}

/// Get pointer event (legacy interface compatibility)
pub fn get_pointer_event() -> Option<InputEvent> {
    if let Some(ref mut ptr) = *INPUT_POINTER.lock_irqsave() {
        ptr.read_event()
    } else {
        None
    }
}

// ════════════════ input::event ════════════════════════
// (was input/event.rs)
// Input event definitions
//
// evdev compatible input event interface
