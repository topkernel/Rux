//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! ext4 extent-tree walk below the root (tests/ext4_extent_walk.rs).
//!
//! `ext4_ext_get_block` maps one logical block through an inode's extent
//! tree: an index entry of the root names the first tree block, and each
//! tree block is either an index (it names the next block down) or a
//! leaf (it names the physical block). The walk is driven here on
//! synthetic tree blocks. The bug it guards: the walker followed a
//! leaf's physical block as if it were the next block to read, so every
//! inode whose tree is deeper than its root (`/usr/bin`,
//! `/var/lib/dpkg/info` on the desktop image) mapped to EIO, and
//! unlink and rename in those directories failed.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use super::test_group_start;
use crate::fs::ext4::extent::{ExtentNodeStep, extent_node_step, walk_extent_blocks};

const MAGIC: u16 = 0xf30a;
/// Byte size of struct ext4_extent_header, followed by 12-byte entries.
const HDR: usize = 12;
/// Entries that fit one 4 KiB block: (4096 - 12) / 12.
const MAX_SLOTS_4K: u16 = ((4096 - HDR) / 12) as u16;

const EIO: i32 = crate::errno::Errno::IOError.as_neg_i32();

fn wr16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn wr32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/// One 4 KiB extent-tree block: the header, the rest zero.
fn node(depth: u16, entries: u16, max: u16) -> alloc::vec::Vec<u8> {
    let mut b = alloc::vec![0u8; 4096];
    wr16(&mut b, 0, MAGIC);
    wr16(&mut b, 2, entries);
    wr16(&mut b, 4, max);
    wr16(&mut b, 6, depth);
    b
}

/// A leaf block holding `(first logical block, length, first physical block)`.
fn leaf(extents: &[(u32, u16, u64)]) -> alloc::vec::Vec<u8> {
    let mut b = node(0, extents.len() as u16, MAX_SLOTS_4K);
    for (i, &(first, len, phys)) in extents.iter().enumerate() {
        let o = HDR + i * 12;
        wr32(&mut b, o, first);
        wr16(&mut b, o + 4, len);
        wr16(&mut b, o + 6, (phys >> 32) as u16);
        wr32(&mut b, o + 8, phys as u32);
    }
    b
}

/// An index block at `depth` holding `(first logical block, child block)`.
fn index(depth: u16, entries: &[(u32, u64)]) -> alloc::vec::Vec<u8> {
    let mut b = node(depth, entries.len() as u16, MAX_SLOTS_4K);
    for (i, &(first, child)) in entries.iter().enumerate() {
        let o = HDR + i * 12;
        wr32(&mut b, o, first);
        wr32(&mut b, o + 4, child as u32);
        wr16(&mut b, o + 8, (child >> 32) as u16);
    }
    b
}

/// Blocks the reader answers: the tree nodes, and nothing else. A
/// physical data block is not in it — reading one as a tree node fails.
type Blocks = alloc::collections::BTreeMap<u64, alloc::vec::Vec<u8>>;

fn walk(tree: &Blocks, start: u64, logical: u64) -> Result<u64, i32> {
    walk_extent_blocks(start, |block| {
        tree.get(&block).and_then(|node| extent_node_step(node, logical, 4096).ok())
    })
}

pub fn test_ext4_extent_walk() {
    test_group_start("ext4 extent tree walk");

    // index 500: logical 0-3 -> leaf 501, logical 4-5 -> leaf 502
    // leaf 501: logical 0-2 at 800-802, logical 3 at 900
    // leaf 502: logical 4-5 at 1000-1001
    let mut tree = Blocks::new();
    tree.insert(500, index(1, &[(0, 501), (4, 502)]));
    tree.insert(501, leaf(&[(0, 3, 800), (3, 1, 900)]));
    tree.insert(502, leaf(&[(4, 2, 1000)]));
    // two index levels above leaf 501: 510 -> 511 -> 501
    tree.insert(510, index(2, &[(0, 511)]));
    tree.insert(511, index(1, &[(0, 501)]));
    // an index that names itself
    tree.insert(520, index(1, &[(0, 520)]));
    // an index whose first entry starts at logical 8
    tree.insert(530, index(1, &[(8, 502)]));

    // ---- index then leaf: the leaf's answer is the result ---------------
    test_assert_eq!(walk(&tree, 500, 0), Ok(800), "ext4w: first extent start");
    test_assert_eq!(walk(&tree, 500, 2), Ok(802), "ext4w: first extent end");
    test_assert_eq!(walk(&tree, 500, 3), Ok(900), "ext4w: second extent in the leaf");
    test_assert_eq!(walk(&tree, 500, 4), Ok(1000), "ext4w: second leaf through the index");
    test_assert_eq!(walk(&tree, 500, 5), Ok(1001), "ext4w: second extent end");
    test_assert_eq!(walk(&tree, 500, 6), Ok(0), "ext4w: past the last extent is a hole");
    test_assert_eq!(walk(&tree, 500, 1_000_000), Ok(0), "ext4w: far past the tree is a hole");

    // ---- more than one index level ---------------------------------------
    test_assert_eq!(walk(&tree, 510, 2), Ok(802), "ext4w: two index levels");

    // ---- the walk may start at a leaf ------------------------------------
    test_assert_eq!(walk(&tree, 501, 1), Ok(801), "ext4w: walk starts at a leaf");

    // ---- a logical block below an index's first entry --------------------
    test_assert_eq!(walk(&tree, 530, 2), Ok(0), "ext4w: below the first index entry");

    // ---- unreadable block, block cycle -----------------------------------
    test_assert_eq!(walk(&tree, 999, 0), Err(EIO), "ext4w: missing block");
    test_assert_eq!(walk(&tree, 520, 0), Err(EIO), "ext4w: index cycle stops at the depth limit");

    // ---- what one node says, by node kind --------------------------------
    let idx = &tree[&500];
    test_assert_eq!(extent_node_step(idx, 0, 4096), Ok(ExtentNodeStep::Child(501)), "ext4w: index picks the first child");
    test_assert_eq!(extent_node_step(idx, 4, 4096), Ok(ExtentNodeStep::Child(502)), "ext4w: index picks the second child");
    test_assert_eq!(extent_node_step(&tree[&530], 2, 4096), Ok(ExtentNodeStep::Hole), "ext4w: index below its entries");
    test_assert_eq!(extent_node_step(&tree[&501], 1, 4096), Ok(ExtentNodeStep::Mapped(801)), "ext4w: leaf maps its extent");
    test_assert_eq!(extent_node_step(&tree[&501], 4, 4096), Ok(ExtentNodeStep::Hole), "ext4w: leaf without a match");

    // ---- forged headers --------------------------------------------------
    // A buffer shifted off the alignment of the on-disk fields is not a
    // node: EIO before any typed view of it is formed (a view of an
    // unaligned buffer is undefined, and the suite build for aarch64
    // checks alignment).
    let bad = node(0, 1, MAX_SLOTS_4K);
    test_assert_eq!(extent_node_step(&bad[1..], 0, 4096), Err(EIO), "ext4w: shifted buffer is not a node");
    let mut bad = node(0, 1, MAX_SLOTS_4K);
    wr16(&mut bad, 0, MAGIC ^ 0xffff);
    test_assert_eq!(extent_node_step(&bad, 0, 4096), Err(EIO), "ext4w: wrong magic on an aligned buffer");
    let mut bad = node(0, 3, 2);
    bad[HDR..HDR + 36].copy_from_slice(&leaf(&[(0, 1, 1), (1, 1, 2), (2, 1, 3)])[HDR..HDR + 36]);
    test_assert_eq!(extent_node_step(&bad, 0, 4096), Err(EIO), "ext4w: more entries than eh_max");
    let bad = node(0, 1, MAX_SLOTS_4K + 1);
    test_assert_eq!(extent_node_step(&bad, 0, 4096), Err(EIO), "ext4w: eh_max past the block capacity");

    // ---- the capacity follows the block size -----------------------------
    let small = leaf(&[(0, 1, 10)]);
    test_assert_eq!(extent_node_step(&small[..1024], 0, 1024), Err(EIO), "ext4w: 4 KiB header in a 1 KiB block");
    let mut small = node(0, 1, ((1024 - HDR) / 12) as u16);
    small[HDR..HDR + 12].copy_from_slice(&leaf(&[(0, 1, 10)])[HDR..HDR + 12]);
    test_assert_eq!(extent_node_step(&small[..1024], 0, 1024), Ok(ExtentNodeStep::Mapped(10)), "ext4w: 1 KiB block");
}
