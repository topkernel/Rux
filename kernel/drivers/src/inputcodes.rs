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

use crate::hotpath::{EV_ABS, EV_KEY, EV_REL, KEY_0};


/// Miscellaneous event
pub const EV_MSC: u16 = 0x04;

// ============================================================================
// Relative coordinate axis codes (EV_REL)
// ============================================================================

/// X-axis relative movement
pub const REL_X: u16 = 0x00;
/// Y-axis relative movement
pub const REL_Y: u16 = 0x01;
/// Wheel
pub const REL_WHEEL: u16 = 0x08;

// ============================================================================
// Absolute coordinate axis codes (EV_ABS)
// ============================================================================
/// Multi-touch slot
pub const ABS_MT_SLOT: u16 = 0x2f;
/// Multi-touch X
pub const ABS_MT_POSITION_X: u16 = 0x35;
/// Multi-touch Y
pub const ABS_MT_POSITION_Y: u16 = 0x36;
/// Multi-touch tracking ID
pub const ABS_MT_TRACKING_ID: u16 = 0x39;

// ============================================================================
// Button codes (EV_KEY) - mouse
// ============================================================================

/// Mouse left button
pub const BTN_LEFT: u16 = 0x110;
/// Mouse right button
pub const BTN_RIGHT: u16 = 0x111;
/// Mouse middle button
pub const BTN_MIDDLE: u16 = 0x112;
/// Mouse side button
pub const BTN_SIDE: u16 = 0x113;
/// Mouse extra button
pub const BTN_EXTRA: u16 = 0x114;

// ============================================================================
// Button codes (EV_KEY) - keyboard
// ============================================================================

/// Keyboard key base (KEY_0 = 11)
pub const KEY_ESC: u16 = 0x01;
pub const KEY_MINUS: u16 = 0x0c;
pub const KEY_EQUAL: u16 = 0x0d;
pub const KEY_LEFTBRACE: u16 = 0x1a;
pub const KEY_RIGHTBRACE: u16 = 0x1b;
pub const KEY_SEMICOLON: u16 = 0x27;
pub const KEY_APOSTROPHE: u16 = 0x28;
pub const KEY_GRAVE: u16 = 0x29;
pub const KEY_LEFTSHIFT: u16 = 0x2a;
pub const KEY_BACKSLASH: u16 = 0x2b;
pub const KEY_COMMA: u16 = 0x33;
pub const KEY_DOT: u16 = 0x34;
pub const KEY_SLASH: u16 = 0x35;
pub const KEY_RIGHTSHIFT: u16 = 0x36;
pub const KEY_KPASTERISK: u16 = 0x37;
pub const KEY_CAPSLOCK: u16 = 0x3a;

/// Arrow keys
pub const KEY_UP: u16 = 0x67;
pub const KEY_DOWN: u16 = 0x6c;
pub const KEY_LEFT: u16 = 0x69;
pub const KEY_RIGHT: u16 = 0x6a;
/// Key repeat
pub const KEY_REPEAT: i32 = 2;

// ============================================================================
// Input event structure (input_event)
// ============================================================================
