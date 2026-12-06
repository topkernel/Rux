//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The mount-time check of the ext4 group descriptors
//! (`superblock::DescriptorLayout::check_group`, the reference's
//! `ext4_check_descriptors()`): each group's block bitmap, inode bitmap
//! and inode table lie inside the group and name neither the superblock
//! nor the descriptor table (tests/ext4_group_desc.rs).
//!
//! On 2026-12-06 a test image whose descriptor block had been overwritten
//! was mounted: the three pointers of group 0 read as other blocks'
//! content, and the boot died in the inode table lookup's sector
//! arithmetic.
//!
//! Two real geometries are used. The test image: 4096-byte blocks, the
//! superblock in block 0, one descriptor block, `s_first_data_block` 0,
//! 32768 blocks per group, 8 groups, 8192 inodes of 256 bytes (an inode
//! table of 512 blocks), no FLEX_BG. The Ubuntu 24.04 image: the same
//! with 48 groups and FLEX_BG, its groups' metadata packed behind the
//! first group's descriptor table.

#![forbid(unsafe_code)]

use super::{test_fail, test_group_start, test_pass};
use crate::fs::ext4::superblock::{
    DescriptorFault, DescriptorLayout, DescriptorPart, Ext4GroupDesc,
};

/// What `check_group` answers: the fault, the part and the refused block.
type Verdict = Result<(), (DescriptorPart, DescriptorFault, u64)>;

/// The test image's geometry with `groups` block groups.
fn layout(groups: u64) -> DescriptorLayout {
    DescriptorLayout {
        sb_block: 0,
        last_bg_block: 1,
        first_data_block: 0,
        blocks_per_group: 32768,
        last_fs_block: groups * 32768 - 1,
        itb_per_group: 512,
    }
}

/// The Ubuntu 24.04 image's geometry: `layout(48)`.
fn ubuntu_layout() -> DescriptorLayout {
    layout(48)
}

/// A descriptor whose three pointers are `block`, `inode_block` and
/// `table`, each with its high half at 0.
fn descriptor(block: u64, inode_block: u64, table: u64) -> Ext4GroupDesc {
    let mut gd = Ext4GroupDesc::default();
    gd.bg_block_bitmap_lo = block as u32;
    gd.bg_inode_bitmap_lo = inode_block as u32;
    gd.bg_inode_table_lo = table as u32;
    gd
}

/// A descriptor whose three pointers are given as `(low, high)` halves.
fn halves(
    bitmap: (u64, u32),
    inode_block: (u64, u32),
    table: (u64, u32),
) -> Ext4GroupDesc {
    let mut gd = Ext4GroupDesc::default();
    gd.bg_block_bitmap_lo = bitmap.0 as u32;
    gd.bg_block_bitmap_hi = bitmap.1;
    gd.bg_inode_bitmap_lo = inode_block.0 as u32;
    gd.bg_inode_bitmap_hi = inode_block.1;
    gd.bg_inode_table_lo = table.0 as u32;
    gd.bg_inode_table_hi = table.1;
    gd
}

fn show(verdict: &Verdict) -> alloc::string::String {
    match verdict {
        Ok(()) => alloc::string::String::from("accepted"),
        Err((part, fault, block)) => alloc::format!("{:?} {:?} ({})", part, fault, block),
    }
}

/// Pass when `actual` is `want`.
fn expect(name: &str, actual: Verdict, want: Verdict) {
    match (&actual, &want) {
        (Ok(()), Ok(())) => test_pass(name),
        (Err(actual), Err(want)) if actual == want => test_pass(name),
        _ => test_fail(name, &alloc::format!("got {}, wanted {}", show(&actual), show(&want))),
    }
}

fn refused(part: DescriptorPart, fault: DescriptorFault, block: u64) -> Verdict {
    Err((part, fault, block))
}

const BITMAP: DescriptorPart = DescriptorPart::BlockBitmap;
const INODE_BITMAP: DescriptorPart = DescriptorPart::InodeBitmap;
const INODE_TABLE: DescriptorPart = DescriptorPart::InodeTable;
const ON_SUPERBLOCK: DescriptorFault = DescriptorFault::OverlapsSuperblock;
const ON_DESCRIPTORS: DescriptorFault = DescriptorFault::OverlapsDescriptors;
const OUTSIDE: DescriptorFault = DescriptorFault::NotInGroup;

pub fn test_ext4_group_descriptors() {
    test_group_start("ext4: group descriptors");

    // --- the groups themselves ---
    let image = layout(8);
    let has_64bit = true;
    let no_flex_bg = false;
    let flex_bg = true;
    crate::test_assert_eq!(
        image.group_range(0, 8, no_flex_bg),
        (0, 32767),
        "group 0 spans blocks 0 to 32767"
    );
    crate::test_assert_eq!(
        image.group_range(5, 8, no_flex_bg),
        (5 * 32768, 6 * 32768 - 1),
        "a full group spans blocks_per_group blocks"
    );
    crate::test_assert_eq!(
        image.group_range(7, 8, no_flex_bg),
        (7 * 32768, 8 * 32768 - 1),
        "the last group ends at the filesystem's last block"
    );
    let partial = DescriptorLayout {
        last_fs_block: 300_000,
        ..layout(10)
    };
    crate::test_assert_eq!(
        partial.group_range(9, 10, no_flex_bg),
        (9 * 32768, 300_000),
        "a partial last group ends at the filesystem's last block"
    );
    crate::test_assert_eq!(
        ubuntu_layout().group_range(47, 48, flex_bg),
        (0, 48 * 32768 - 1),
        "with FLEX_BG a group runs from s_first_data_block to the filesystem's last block"
    );

    // --- the images' own tables ---
    expect(
        "the test image's group 0 passes (129 / 130 / 131)",
        image.check_group(0, 8, has_64bit, no_flex_bg, &descriptor(129, 130, 131)),
        Ok(()),
    );
    expect(
        "the test image's group 1 passes (32897 / 32898 / 32899)",
        image.check_group(1, 8, has_64bit, no_flex_bg, &descriptor(32897, 32898, 32899)),
        Ok(()),
    );
    expect(
        "the test image's last group passes (229505 / 229506 / 229507)",
        image.check_group(7, 8, has_64bit, no_flex_bg, &descriptor(229505, 229506, 229507)),
        Ok(()),
    );
    expect(
        "the Ubuntu image's group 1 passes with FLEX_BG (770 / 786 / 1313)",
        ubuntu_layout().check_group(1, 48, has_64bit, flex_bg, &descriptor(770, 786, 1313)),
        Ok(()),
    );
    expect(
        "the Ubuntu image's last group passes with FLEX_BG",
        ubuntu_layout().check_group(
            47,
            48,
            has_64bit,
            flex_bg,
            &descriptor(1_048_591, 1_048_607, 1_056_288),
        ),
        Ok(()),
    );
    expect(
        "the first block after the descriptor table is accepted",
        image.check_group(0, 8, has_64bit, no_flex_bg, &descriptor(2, 3, 4)),
        Ok(()),
    );

    // --- over the superblock and the descriptor table ---
    expect(
        "a block bitmap on the superblock is refused",
        image.check_group(0, 8, has_64bit, no_flex_bg, &descriptor(0, 130, 131)),
        refused(BITMAP, ON_SUPERBLOCK, 0),
    );
    expect(
        "a block bitmap on the descriptor table is refused",
        image.check_group(0, 8, has_64bit, no_flex_bg, &descriptor(1, 130, 131)),
        refused(BITMAP, ON_DESCRIPTORS, 1),
    );
    expect(
        "an inode bitmap on the descriptor table is refused",
        image.check_group(0, 8, has_64bit, no_flex_bg, &descriptor(129, 1, 131)),
        refused(INODE_BITMAP, ON_DESCRIPTORS, 1),
    );
    expect(
        "an inode table on the superblock is refused",
        image.check_group(0, 8, has_64bit, no_flex_bg, &descriptor(129, 130, 0)),
        refused(INODE_TABLE, ON_SUPERBLOCK, 0),
    );

    // --- outside the group ---
    expect(
        "a block bitmap in the next group is refused",
        image.check_group(0, 8, has_64bit, no_flex_bg, &descriptor(32768, 130, 131)),
        refused(BITMAP, OUTSIDE, 32768),
    );
    expect(
        "an inode bitmap below the group's first block is refused",
        image.check_group(1, 8, has_64bit, no_flex_bg, &descriptor(32768, 32767, 32770)),
        refused(INODE_BITMAP, OUTSIDE, 32767),
    );
    expect(
        "an inode table that crosses into the next group is refused",
        image.check_group(0, 8, has_64bit, no_flex_bg, &descriptor(129, 130, 32768 - 511)),
        refused(INODE_TABLE, OUTSIDE, 32768 - 511),
    );
    expect(
        "an inode table that ends on the group's last block passes",
        image.check_group(0, 8, has_64bit, no_flex_bg, &descriptor(129, 130, 32768 - 512)),
        Ok(()),
    );
    expect(
        "an inode table that crosses the filesystem's end is refused",
        image.check_group(
            7,
            8,
            has_64bit,
            no_flex_bg,
            &descriptor(7 * 32768 + 1, 7 * 32768 + 2, 8 * 32768 - 511),
        ),
        refused(INODE_TABLE, OUTSIDE, 8 * 32768 - 511),
    );
    expect(
        "without FLEX_BG the Ubuntu image's group 1 is refused",
        ubuntu_layout().check_group(1, 48, has_64bit, no_flex_bg, &descriptor(770, 786, 1313)),
        refused(BITMAP, OUTSIDE, 770),
    );

    // --- the damaged images, pointer for pointer as their bytes read ---
    expect(
        "the descriptor of the image damaged on 2026-12-06 is refused",
        image.check_group(
            0,
            8,
            true,
            no_flex_bg,
            &halves(
                (403_769_859, 0xf8f1_eae3),
                (875_374_111, 0x140d_06ff),
                (1_346_978_363, 0x3029_221b),
            ),
        ),
        refused(BITMAP, OUTSIDE, 17_938_377_051_875_641_859),
    );
    expect(
        "the descriptor of the first boot of 2026-12-07 is refused",
        image.check_group(0, 8, false, no_flex_bg, &descriptor(17_125_698, 589_830, 0)),
        refused(BITMAP, OUTSIDE, 17_125_698),
    );
    expect(
        "a descriptor filled with 0xaa is refused",
        image.check_group(
            0,
            8,
            true,
            no_flex_bg,
            &halves((0xaaaa_aaaa, 0xaaaa_aaaa), (0xaaaa_aaaa, 0xaaaa_aaaa), (0xaaaa_aaaa, 0xaaaa_aaaa)),
        ),
        refused(BITMAP, OUTSIDE, 0xaaaa_aaaa_aaaa_aaaa),
    );

    // --- INCOMPAT_64BIT ---
    let split = halves((129, 1), (130, 0), (131, 0));
    expect(
        "without INCOMPAT_64BIT the high half of a pointer is ignored",
        image.check_group(0, 8, false, no_flex_bg, &split),
        Ok(()),
    );
    expect(
        "with INCOMPAT_64BIT the high half counts",
        image.check_group(0, 8, true, no_flex_bg, &split),
        refused(BITMAP, OUTSIDE, (1u64 << 32) + 129),
    );
    expect(
        "a pointer past u64 is out of the group, not an overflow",
        image.check_group(
            0,
            8,
            true,
            no_flex_bg,
            &halves(
                (u64::from(u32::MAX), u32::MAX),
                (u64::from(u32::MAX), u32::MAX),
                (u64::from(u32::MAX), u32::MAX),
            ),
        ),
        refused(BITMAP, OUTSIDE, u64::MAX),
    );

    // --- the message ---
    crate::test_assert_eq!(
        OUTSIDE.complaint(17_125_698),
        alloc::string::String::from("not in group (block 17125698)!"),
        "an out-of-group fault reads as the reference words it"
    );
    crate::test_assert_eq!(
        ON_DESCRIPTORS.complaint(1),
        alloc::string::String::from("overlaps block group descriptors"),
        "a descriptor-table overlap reads as the reference words it"
    );
    crate::test_assert_eq!(
        INODE_TABLE.name(),
        "Inode table",
        "the inode table is named as the reference names it"
    );
}
