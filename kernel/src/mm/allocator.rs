//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Memory Allocator Module
//!
//! This module re-exports the Buddy System allocator's public interface.
//! The Buddy System is an efficient memory allocation algorithm that supports O(log n) allocation and deallocation.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

pub use crate::mm::buddy_allocator::{BuddyAllocator, init_heap, init_heap_sized, init_heap_sized_at, HEAP_ALLOCATOR};

// The old BumpAllocator has been deprecated, but the type alias is kept to avoid breaking changes
#[deprecated(note = "Use BuddyAllocator instead")]
pub type BumpAllocator = BuddyAllocator;
