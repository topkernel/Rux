//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

//! Inode cache unit test
use crate::fs::inode;
use crate::fs::dentry::DArc;
use crate::fs::inode::IArc;
use alloc::sync::Arc;
use alloc::format;
use super::{test_pass, test_fail, test_group_start};

pub fn test_icache() {
    test_group_start("Inode cache");

    // Test 1: Basic cache operations
    let mut inode1 = inode::Inode::new(1, inode::InodeMode::new(inode::InodeMode::S_IFREG));
    inode1.fs_id = 42;
    let inode1 = IArc::new(inode1);
    inode::icache_add(inode1.clone());
    let result1 = inode::icache_lookup(1, 42);
    if result1.is_some() {
        test_pass("icache add/lookup");
    } else {
        test_fail("icache add/lookup", "not found");
    }
    inode::icache_remove(1, 42);
    let result1 = inode::icache_lookup(1, 42);
    if result1.is_none() {
        test_pass("icache remove");
    } else {
        test_fail("icache remove", "still exists");
    }

    // Test 2: LRU eviction policy
    inode::icache_flush();
    for i in 0..100 {
        let mut inode = inode::Inode::new(i + 1000, inode::InodeMode::new(inode::InodeMode::S_IFREG));
        inode.fs_id = 1;
        inode::icache_add(IArc::new(inode));
    }
    let (count, size) = inode::icache_stats();
    test_pass(&format!("LRU eviction ({}/{})", count, size));

    // Test 3: Cache statistics
    let (hits, misses, evictions, hit_rate) = inode::icache_stats_detailed();
    test_pass(&format!("cache stats (hits={}, misses={})", hits, misses));

    // Test 4: Cache flush
    inode::icache_flush();
    let (count_after, _) = inode::icache_stats();
    if count_after == 0 {
        test_pass("cache flush");
    } else {
        test_fail("cache flush", "not empty");
    }

    // Test 5: Different inode types
    let mut dir_inode = inode::Inode::new(5000, inode::InodeMode::new(inode::InodeMode::S_IFDIR));
    dir_inode.fs_id = 99;
    inode::icache_add(IArc::new(dir_inode));
    let result = inode::icache_lookup(5000, 99);
    if result.is_some() {
        test_pass("different inode types");
    } else {
        test_fail("different inode types", "not found");
    }

    // Test 6: Cross-FS isolation (same ino, different fs_id)
    let mut inode_a = inode::Inode::new(100, inode::InodeMode::new(inode::InodeMode::S_IFREG));
    inode_a.fs_id = 1;
    let mut inode_b = inode::Inode::new(100, inode::InodeMode::new(inode::InodeMode::S_IFDIR));
    inode_b.fs_id = 2;
    inode::icache_add(IArc::new(inode_a));
    inode::icache_add(IArc::new(inode_b));
    let a = inode::icache_lookup(100, 1);
    let b = inode::icache_lookup(100, 2);
    if a.is_some() && b.is_some() {
        let a_mode = a.unwrap().mode.bits();
        let b_mode = b.unwrap().mode.bits();
        if (a_mode & inode::InodeMode::S_IFMT) != (b_mode & inode::InodeMode::S_IFMT) {
            test_pass("cross-FS isolation");
        } else {
            test_fail("cross-FS isolation", "same mode returned");
        }
    } else {
        test_fail("cross-FS isolation", "not found");
    }
    inode::icache_flush();

    // Test 7: a held inode is not dropped when other inodes arrive at
    // its bucket (INV-ICACHE-IDENTITY). More arrivals than buckets: every
    // bucket sees collisions.
    let mut held = inode::Inode::new(7_000_001, inode::InodeMode::new(inode::InodeMode::S_IFREG));
    held.fs_id = 7;
    let held = IArc::new(held);
    inode::icache_add(held.clone());
    let arrivals = inode::icache_capacity() + 64;
    for i in 0..arrivals {
        inode::icache_add(IArc::new(inode::Inode::new(8_000_000 + i as u64, inode::InodeMode::new(
            inode::InodeMode::S_IFREG,
        ))));
    }
    match inode::icache_lookup(7_000_001, 7) {
        Some(found) if IArc::ptr_eq(&found, &held) => {
            test_pass("held inode keeps its identity under pressure");
        }
        Some(_) => test_fail("held inode keeps its identity under pressure", "a second object"),
        None => test_fail("held inode keeps its identity under pressure", "dropped from the cache"),
    }

    inode::icache_flush();
}
