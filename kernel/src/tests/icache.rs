//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

//! Inode cache unit test
use crate::fs::inode;
use alloc::sync::Arc;
use alloc::format;
use super::{test_pass, test_fail, test_group_start};

pub fn test_icache() {
    test_group_start("Inode cache");

    // Test 1: Basic cache operations
    let mut inode1 = inode::Inode::new(1, inode::InodeMode::new(inode::InodeMode::S_IFREG));
    inode1.fs_id = 42;
    let inode1 = Arc::new(inode1);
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

    // Test 2: an entry leaves at its release, not when another arrives
    inode::icache_flush();
    for i in 0..100 {
        let mut inode = inode::Inode::new(i + 1000, inode::InodeMode::new(inode::InodeMode::S_IFREG));
        inode.fs_id = 1;
        inode::icache_add(Arc::new(inode));
    }
    let (count, size) = inode::icache_stats();
    let mut left = true;
    for i in 0..100 {
        inode::icache_release(i + 1000, 1);
        if inode::icache_lookup(i + 1000, 1).is_some() {
            left = false;
        }
    }
    let (after, _) = inode::icache_stats();
    match (count == 100, left, after) {
        (true, true, 0) => test_pass(&format!(
            "icache release: 100 unreferenced entries stay until released and all leave ({}/{})",
            count, size)),
        (false, _, _) => test_fail("icache release: entries stay until released",
            &format!("{} of 100 entries after the arrivals", count)),
        (_, false, _) => test_fail("icache release: entries leave at the release",
            "an entry is still in the cache after its release"),
        (_, _, n) => test_fail("icache release: entries leave at the release",
            &format!("{} entries left after 100 releases", n)),
    }

    // Test 2b: a held inode is not released by a release attempt
    let mut held_b = inode::Inode::new(1_500_000, inode::InodeMode::new(inode::InodeMode::S_IFREG));
    held_b.fs_id = 3;
    let held_b = Arc::new(held_b);
    inode::icache_add(held_b.clone());
    inode::icache_release(1_500_000, 3);
    let still = inode::icache_lookup(1_500_000, 3).is_some_and(|f| Arc::ptr_eq(&f, &held_b));
    if still {
        test_pass("icache release: a held inode stays");
    } else {
        test_fail("icache release: a held inode stays", "it left the cache while held");
    }
    drop(held_b);
    inode::icache_release(1_500_000, 3);
    if inode::icache_lookup(1_500_000, 3).is_none() {
        test_pass("icache release: the same inode leaves once nobody holds it");
    } else {
        test_fail("icache release: the same inode leaves once nobody holds it", "still cached");
    }

    // Test 2c: the inode of a dentry leaves with the dentry (the note
    // the dentry's destructor makes, tried by the next processing point)
    let mut di = inode::Inode::new(1_600_000, inode::InodeMode::new(inode::InodeMode::S_IFREG));
    di.fs_id = 4;
    let di = Arc::new(di);
    inode::icache_add(di.clone());
    {
        let d = Arc::new(crate::fs::dentry::Dentry::new(alloc::string::String::from("gone")));
        d.set_inode(di.clone());
    }
    // The dentry is gone; this test's own reference is the inode's last
    // holder outside the cache.
    let early = inode::icache_lookup(1_600_000, 4).is_none();
    drop(di);
    crate::fs::dentry::dentry_process_inode_releases();
    match (early, inode::icache_lookup(1_600_000, 4)) {
        (true, _) => test_fail("icache release: the inode leaves with its dentry",
            "the inode left the cache while it was held"),
        (false, None) => test_pass("icache release: the inode leaves with its dentry"),
        (false, Some(_)) => test_fail("icache release: the inode leaves with its dentry",
            "still cached after the dentry died and the notes were tried"),
    }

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
    inode::icache_add(Arc::new(dir_inode));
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
    inode::icache_add(Arc::new(inode_a));
    inode::icache_add(Arc::new(inode_b));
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

    // Test 7: a held inode keeps its identity when other inodes arrive
    // at its bucket (INV-ICACHE-IDENTITY). More arrivals than buckets:
    // every bucket sees collisions. The arrivals stay too (nothing is
    // evicted to make room); they leave at their release.
    let mut held = inode::Inode::new(7_000_001, inode::InodeMode::new(inode::InodeMode::S_IFREG));
    held.fs_id = 7;
    let held = Arc::new(held);
    inode::icache_add(held.clone());
    let arrivals = inode::icache_capacity() + 64;
    for i in 0..arrivals {
        inode::icache_add(Arc::new(inode::Inode::new(8_000_000 + i as u64, inode::InodeMode::new(
            inode::InodeMode::S_IFREG,
        ))));
    }
    match inode::icache_lookup(7_000_001, 7) {
        Some(found) if Arc::ptr_eq(&found, &held) => {
            test_pass("held inode keeps its identity under pressure");
        }
        Some(_) => test_fail("held inode keeps its identity under pressure", "a second object"),
        None => test_fail("held inode keeps its identity under pressure", "dropped from the cache"),
    }

    drop(held);
    inode::icache_flush();

    // Test 8: the arrivals of test 7 all leave when they are released.
    let arrivals = inode::icache_capacity() + 64;
    for i in 0..arrivals {
        let mut inode = inode::Inode::new(8_000_000 + i as u64, inode::InodeMode::new(
            inode::InodeMode::S_IFREG,
        ));
        inode.fs_id = 8;
        inode::icache_add(Arc::new(inode));
    }
    for i in 0..arrivals {
        inode::icache_release(8_000_000 + i as u64, 8);
    }
    let (left, _) = inode::icache_stats();
    if left == 0 {
        test_pass(&format!("icache release: {} arrivals past the bucket count all leave", arrivals));
    } else {
        test_fail("icache release: arrivals past the bucket count all leave",
            &format!("{} entries left", left));
    }

    inode::icache_flush();

    // Test 9: an arrival that finds its key taken gets the inode the
    // cache holds (`icache_get_or_insert`), so that no caller goes on
    // with a second object of one on-disk inode. A plain add left the
    // caller with its own object, which no lookup reached.
    let mut first = inode::Inode::new(9_000_001, inode::InodeMode::new(inode::InodeMode::S_IFREG));
    first.fs_id = 9;
    let first = Arc::new(first);
    let arrived_first = inode::icache_get_or_insert(first.clone());
    let mut second = inode::Inode::new(9_000_001, inode::InodeMode::new(inode::InodeMode::S_IFREG));
    second.fs_id = 9;
    let second = Arc::new(second);
    let arrived_second = inode::icache_get_or_insert(second.clone());
    match inode::icache_lookup(9_000_001, 9) {
        Some(found) if Arc::ptr_eq(&arrived_first, &first)
            && Arc::ptr_eq(&arrived_second, &first)
            && Arc::ptr_eq(&found, &first) => {
            test_pass("an arrival that finds its key taken gets the cached inode");
        }
        _ => test_fail(
            "an arrival that finds its key taken gets the cached inode",
            "an arrival handed out a second object, or the lookup finds another one",
        ),
    }
    drop((arrived_first, arrived_second, second));
    inode::icache_remove(9_000_001, 9);
    if inode::icache_lookup(9_000_001, 9).is_none() {
        test_pass("the removed entry is gone");
    } else {
        test_fail("the removed entry is gone", "still there");
    }

    inode::icache_flush();
}
