//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The ext4 on-disk structure parsers (tests/ext4_parse.rs): the group
//! descriptor decode for both the 32-byte and the 64-byte on-disk
//! layouts. The 32-byte case is the one the mount path used to get
//! wrong (the whole descriptor silently decoded as zero).

use crate::fs::ext4::superblock::{parse_group_desc, GROUP_DESC_SIZE_64};

/// A 32-byte on-disk descriptor image: the low halves only, the layout
/// a filesystem without INCOMPAT_64BIT stores.
fn image32(block_bitmap: u32, inode_bitmap: u32, inode_table: u32, free_blocks: u16) -> [u8; 32] {
    let mut b = [0u8; 32];
    b[0..4].copy_from_slice(&block_bitmap.to_le_bytes());
    b[4..8].copy_from_slice(&inode_bitmap.to_le_bytes());
    b[8..12].copy_from_slice(&inode_table.to_le_bytes());
    b[12..14].copy_from_slice(&free_blocks.to_le_bytes());
    b
}

pub fn test_ext4_parse() {
    crate::tests::test_group_start("ext4: structure parsers");

    // A 32-byte descriptor decodes with the low fields preserved and the
    // high halves zero.
    let img = image32(0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4711);
    let gd = parse_group_desc(&img).expect("32-byte descriptor decodes");
    crate::test_assert_eq!(gd.bg_block_bitmap_lo, 0x1111_1111, "ext4: 32-bit layout reads the block bitmap");
    crate::test_assert_eq!(gd.bg_inode_bitmap_lo, 0x2222_2222, "ext4: 32-bit layout reads the inode bitmap");
    crate::test_assert_eq!(gd.bg_inode_table_lo, 0x3333_3333, "ext4: 32-bit layout reads the inode table");
    crate::test_assert_eq!(gd.bg_free_blocks_count_lo, 0x4711, "ext4: 32-bit layout reads the free count");
    crate::test_assert_eq!(gd.bg_block_bitmap_hi, 0, "ext4: 32-bit layout leaves the high halves zero");
    crate::test_assert_eq!(gd.bg_inode_table_hi, 0, "ext4: 32-bit layout leaves the table high zero");
    crate::test_assert_eq!(gd.bg_reserved, 0, "ext4: 32-bit layout leaves the tail zero");

    // A padded 64-byte image (the desc_size a 64-bit filesystem carries)
    // decodes through the same path, high halves this time from the
    // image: the hi fields sit at fixed offsets in the 64-byte layout
    // (block_bitmap_hi at 32).
    let mut full = [0u8; GROUP_DESC_SIZE_64];
    full[..32].copy_from_slice(&image32(1, 2, 3, 4));
    full[32..36].copy_from_slice(&0x5u32.to_le_bytes());
    full[40..44].copy_from_slice(&0x7u32.to_le_bytes());
    let gd = parse_group_desc(&full).expect("64-byte descriptor decodes");
    crate::test_assert_eq!(gd.bg_block_bitmap_lo, 1, "ext4: 64-bit layout reads the low bitmap");
    crate::test_assert_eq!(gd.bg_block_bitmap_hi, 0x5, "ext4: 64-bit layout reads the high bitmap");
    crate::test_assert_eq!(gd.bg_inode_table_lo, 3, "ext4: 64-bit layout reads the low table");
    crate::test_assert_eq!(gd.bg_inode_table_hi, 0x7, "ext4: 64-bit layout reads the high table");
    crate::test_assert_eq!(gd.bg_free_blocks_count_lo, 4, "ext4: 64-bit layout reads the free count");

    // A block longer than the descriptor (the mount path hands the whole
    // descriptor block sliced by desc_size, but the decoder accepts
    // over-long slices by reading the head) still decodes.
    let mut over = [0u8; 96];
    over[..64].copy_from_slice(&full);
    let gd = parse_group_desc(&over).expect("an over-long image decodes by its head");
    crate::test_assert_eq!(gd.bg_block_bitmap_hi, 0x5, "ext4: an over-long image keeps the 64-bit head");

    // Shorter than the base layout: refused, not zero-filled.
    crate::test_assert!(parse_group_desc(&img[..16]).is_none(), "ext4: a truncated descriptor is refused");
    crate::test_assert!(parse_group_desc(&[]).is_none(), "ext4: an empty descriptor is refused");
}
