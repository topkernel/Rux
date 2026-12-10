#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! ext4 superblock and disk structure definitions

use core::mem;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4SuperBlockOnDisk {
    /// inode count
    pub s_inodes_count: u32,
    /// block count
    pub s_blocks_count: u32,
    /// reserved block count
    pub s_r_blocks_count: u32,
    /// free block count
    pub s_free_blocks_count: u32,
    /// free inode count
    pub s_free_inodes_count: u32,
    /// first data block
    pub s_first_data_block: u32,
    /// block size (log2)
    pub s_log_block_size: u32,
    /// cluster size (log2)
    pub s_log_cluster_size: u32,
    /// blocks per group
    pub s_blocks_per_group: u32,
    /// clusters per group
    pub s_clusters_per_group: u32,
    /// inodes per group
    pub s_inodes_per_group: u32,
    /// mount time
    pub s_mtime: u32,
    /// write time
    pub s_wtime: u32,
    /// mount count
    pub s_mnt_count: u16,
    /// max mount count
    pub s_max_mnt_count: i16,
    /// magic number (0xEF53)
    pub s_magic: u16,
    /// state
    pub s_state: u16,
    /// error handling
    pub s_errors: u16,
    /// minor version
    pub s_minor_rev_level: u16,
    /// last check time
    pub s_lastcheck: u32,
    /// check interval
    pub s_checkinterval: u32,
    /// creator OS
    pub s_creator_os: u32,
    /// version number
    pub s_rev_level: u32,
    /// reserved UID
    pub s_def_resuid: u16,
    /// reserved GID
    pub s_def_resgid: u16,
    /// first non-reserved inode
    pub s_first_ino: u32,
    /// inode size
    pub s_inode_size: u16,
    /// block group number
    pub s_block_group_nr: u16,
    /// feature compatibility flags
    pub s_feature_compat: u32,
    /// feature incompatibility flags
    pub s_feature_incompat: u32,
    /// read-only compatibility feature flags
    pub s_feature_ro_compat: u32,
    /// UUID
    pub s_uuid: [u8; 16],
    /// volume name
    pub s_volume_name: [u8; 16],
    /// last mounted directory
    pub s_last_mounted: [u8; 64],
    /// algorithm bitmap
    pub s_algorithm_usage_bitmap: u32,
    /// preallocation inode count
    pub s_prealloc_blocks: u8,
    /// preallocation directory count
    pub s_prealloc_dir_blocks: u8,
    /// reserved GDT blocks
    pub s_reserved_gdt_blocks: u16,
    /// journal UUID
    pub s_journal_uuid: [u8; 16],
    /// journal inode number
    pub s_journal_inum: u32,
    /// journal device
    pub s_journal_dev: u32,
    /// last orphan inode position
    pub s_last_orphan: u32,
    /// hash seed
    pub s_hash_seed: [u32; 4],
    /// default hash version
    pub s_def_hash_version: u8,
    /// journal backup type
    pub s_jnl_backup_type: u8,
    /// descriptor size
    pub s_desc_size: u16,
    /// default mount options
    pub s_default_mount_opts: u32,
    /// first meta block group
    pub s_first_meta_bg: u32,
    /// filesystem creation time
    pub s_mkfs_time: u32,
    /// journal backup blocks
    pub s_jnl_blocks: [u32; 17],
    /// blocks count below 4KB
    pub s_blocks_count_hi: u32,
    /// reserved blocks count below 4KB
    pub s_r_blocks_count_hi: u32,
    /// free blocks count below 4KB
    pub s_free_blocks_count_hi: u32,
    /// minimum extra inode size
    pub s_min_extra_isize: u16,
    /// desired extra inode size
    pub s_want_extra_isize: u16,
    /// flags
    pub s_flags: u32,
    /// RAID stride
    pub s_raid_stride: u16,
    /// RAID stripe width
    pub s_raid_stripe_width: u32,
    /// journal data block group
    pub s_log_groups_per_flex: u8,
    /// checksum type
    pub s_checksum_type: u8,
    /// repair time
    pub s_encryption_level: u8,
    /// reserved pads
    pub s_reserved_pad: u8,
    /// KB written block count
    pub s_kbytes_written: u64,
    /// snapshot inode number
    pub s_snapshot_inum: u32,
    /// snapshot ID
    pub s_snapshot_id: u32,
    /// snapshot reserved blocks
    pub s_snapshot_r_blocks_count: u64,
    /// snapshot list
    pub s_snapshot_list: u32,
    /// error bitmap location
    pub s_error_count: u32,
    /// error first time
    pub s_first_error_time: u32,
    /// error first inode
    pub s_first_error_ino: u32,
    /// error first block
    pub s_first_error_block: u64,
    /// error first function
    pub s_first_error_func: [u8; 32],
    /// error first line
    pub s_first_error_line: u32,
    /// error last time
    pub s_last_error_time: u32,
    /// error last inode
    pub s_last_error_ino: u32,
    /// error last block
    pub s_last_error_block: u64,
    /// error last function
    pub s_last_error_func: [u8; 32],
    /// error last line
    pub s_last_error_line: u32,
    /// mount options
    pub s_mount_opts: u64,
    /// user quota inode
    pub s_usr_quota_inum: u32,
    /// group quota inode
    pub s_grp_quota_inum: u32,
    /// missing checksum count
    pub s_overhead_clusters: u32,
    /// backup superblock
    pub s_backup_bgs: [u32; 2],
    /// encryption algorithm
    pub s_encrypt_algos: [u8; 4],
    /// encryption key
    pub s_encrypt_pw_salt: [u8; 16],
    /// lninks location
    pub s_lpf_ino: u32,
    /// project quota inode
    pub s_prj_quota_inum: u32,
    /// checksum seed
    pub s_checksum_seed: u32,
    /// features
    pub s_wtime_hi: u32,
    /// inode depth
    pub s_inode_bitmap_high: u64,
    /// inode depth
    pub s_inode_table_high: u64,
    /// reserved
    pub s_reserved: [u32; 98],
}

impl Default for Ext4SuperBlockOnDisk {
    fn default() -> Self {
        // SAFETY: Ext4SuperBlockOnDisk is #[repr(C)] with all integer fields;
        // zeroed memory is a valid representation.
        crate::fs::edges::zeroed_repr_c()
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4SuperBlockInfo {
    /// total inode count
    pub s_inodes_count: u32,
    /// total block count
    pub s_blocks_count: u64,
    /// total reserved block count
    pub s_r_blocks_count: u64,
    /// total free block count
    pub s_free_blocks_count: u64,
    /// total free inode count
    pub s_free_inodes_count: u32,
    /// first data block
    pub s_first_data_block: u32,
    /// block size (log2)
    pub s_log_block_size: u32,
    /// blocks per group
    pub s_blocks_per_group: u32,
    /// inodes per group
    pub s_inodes_per_group: u32,
    /// journal inode number
    pub s_journal_inum: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4GroupDesc {
    /// block bitmap block number (low)
    pub bg_block_bitmap_lo: u32,
    /// inode bitmap block number (low)
    pub bg_inode_bitmap_lo: u32,
    /// inode table start block number (low)
    pub bg_inode_table_lo: u32,
    /// free block count (low)
    pub bg_free_blocks_count_lo: u16,
    /// free inode count (low)
    pub bg_free_inodes_count_lo: u16,
    /// used directory count (low)
    pub bg_used_dirs_count_lo: u16,
    /// flags
    pub bg_flags: u16,
    /// exclude bitmap snapshot (low)
    pub bg_exclude_bitmap_lo: u32,
    /// block bitmap checksum (low)
    pub bg_block_bitmap_csum_lo: u16,
    /// inode bitmap checksum (low)
    pub bg_inode_bitmap_csum_lo: u16,
    /// itable unused (low)
    pub bg_itable_unused_lo: u16,
    /// checksum
    pub bg_checksum: u16,
    // --- 64-bit extension fields (present when INCOMPAT_64BIT) ---
    /// block bitmap block number (high)
    pub bg_block_bitmap_hi: u32,
    /// inode bitmap block number (high)
    pub bg_inode_bitmap_hi: u32,
    /// inode table start block number (high)
    pub bg_inode_table_hi: u32,
    /// free block count (high)
    pub bg_free_blocks_count_hi: u16,
    /// free inode count (high)
    pub bg_free_inodes_count_hi: u16,
    /// used directory count (high)
    pub bg_used_dirs_count_hi: u16,
    /// itable unused (high)
    pub bg_itable_unused_hi: u16,
    /// exclude bitmap block (high)
    pub bg_exclude_bitmap_hi: u32,
    /// block bitmap checksum (high)
    pub bg_block_bitmap_csum_hi: u16,
    /// inode bitmap checksum (high)
    pub bg_inode_bitmap_csum_hi: u16,
    /// reserved
    pub bg_reserved: u32,
}

impl Ext4GroupDesc {
    /// The group's block bitmap block: the low half, and the high half
    /// when the filesystem has INCOMPAT_64BIT (`has_64bit`).
    pub fn block_bitmap(&self, has_64bit: bool) -> u64 {
        self.block(u64::from(self.bg_block_bitmap_lo), self.bg_block_bitmap_hi, has_64bit)
    }

    /// The group's inode bitmap block (same rule as [`Self::block_bitmap`]).
    pub fn inode_bitmap(&self, has_64bit: bool) -> u64 {
        self.block(u64::from(self.bg_inode_bitmap_lo), self.bg_inode_bitmap_hi, has_64bit)
    }

    /// The group's first inode-table block (same rule as [`Self::block_bitmap`]).
    pub fn inode_table(&self, has_64bit: bool) -> u64 {
        self.block(u64::from(self.bg_inode_table_lo), self.bg_inode_table_hi, has_64bit)
    }

    /// A block number of a descriptor: `lo`, with `hi` above it when the
    /// filesystem has INCOMPAT_64BIT (the reference's `ext4_block_bitmap()`
    /// and its two siblings read the high half only then).
    fn block(&self, lo: u64, hi: u32, has_64bit: bool) -> u64 {
        if has_64bit {
            lo | (u64::from(hi) << 32)
        } else {
            lo
        }
    }
}

impl Default for Ext4GroupDesc {
    fn default() -> Self {
        // SAFETY: Ext4GroupDesc is #[repr(C)] with all integer fields;
        // zeroed memory is a valid representation.
        crate::fs::edges::zeroed_repr_c()
    }
}

/// The struct's on-disk size with INCOMPAT_64BIT.
pub const GROUP_DESC_SIZE_64: usize = core::mem::size_of::<Ext4GroupDesc>();

/// Decode one group descriptor from its on-disk image.
///
/// A filesystem without INCOMPAT_64BIT stores 32-byte descriptors (the
/// low halves only); a 64-bit one stores `size_of::<Ext4GroupDesc>()`
/// bytes from `s_desc_size`. The low fields live at the same offsets in
/// both layouts, so a short image decodes with the high halves zero —
/// exactly what the reference's `ext4_get_group_desc` sees through its
/// `s_desc_size`-sized reads. `None` when the slice is shorter than the
/// 32-byte base layout.
pub fn parse_group_desc(image: &[u8]) -> Option<Ext4GroupDesc> {
    if image.len() < 32 {
        return None;
    }
    if image.len() >= GROUP_DESC_SIZE_64 {
        return crate::safety::bytes::from_bytes::<Ext4GroupDesc>(image);
    }
    let mut full = [0u8; GROUP_DESC_SIZE_64];
    full[..image.len()].copy_from_slice(image);
    crate::safety::bytes::from_bytes::<Ext4GroupDesc>(&full)
}

/// The pointer of a group descriptor that [`DescriptorLayout::check_group`]
/// refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescriptorPart {
    /// `bg_block_bitmap`
    BlockBitmap,
    /// `bg_inode_bitmap`
    InodeBitmap,
    /// `bg_inode_table`
    InodeTable,
}

impl DescriptorPart {
    /// The reference's name for the pointer in its mount-time message.
    pub fn name(self) -> &'static str {
        match self {
            DescriptorPart::BlockBitmap => "Block bitmap",
            DescriptorPart::InodeBitmap => "Inode bitmap",
            DescriptorPart::InodeTable => "Inode table",
        }
    }
}

/// Why [`DescriptorLayout::check_group`] refuses a pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DescriptorFault {
    /// The pointer names the superblock's block.
    OverlapsSuperblock,
    /// The pointer names a block of the group descriptor table.
    OverlapsDescriptors,
    /// The pointer, an inode table with its last block, lies outside the
    /// group.
    NotInGroup,
}

impl DescriptorFault {
    /// The reference's wording for the fault in its mount-time message;
    /// `block` is the refused block number.
    pub fn complaint(self, block: u64) -> alloc::string::String {
        match self {
            DescriptorFault::OverlapsSuperblock => {
                alloc::string::String::from("overlaps superblock")
            }
            DescriptorFault::OverlapsDescriptors => {
                alloc::string::String::from("overlaps block group descriptors")
            }
            DescriptorFault::NotInGroup => {
                alloc::format!("not in group (block {})!", block)
            }
        }
    }
}

/// Where the metadata of every block group must lie: the superblock
/// geometry a filesystem's group descriptors are checked against at mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DescriptorLayout {
    /// The superblock's block: 1 with 1024-byte blocks, 0 above.
    pub sb_block: u64,
    /// The last block of the descriptor table that follows the superblock.
    pub last_bg_block: u64,
    /// `s_first_data_block`.
    pub first_data_block: u64,
    /// `s_blocks_per_group`.
    pub blocks_per_group: u64,
    /// The filesystem's last block.
    pub last_fs_block: u64,
    /// Blocks in one group's inode table.
    pub itb_per_group: u64,
}

impl DescriptorLayout {
    /// The first and the last block of block group `group`, out of
    /// `groups`: a full group is `blocks_per_group` blocks from
    /// `first_data_block`, and the last group ends at the filesystem's
    /// last block. With FLEX_BG the groups' metadata may sit anywhere in
    /// the filesystem, so every group runs from `first_data_block` to the
    /// last block.
    pub fn group_range(&self, group: u32, groups: u32, flex_bg: bool) -> (u64, u64) {
        let first = if flex_bg {
            self.first_data_block
        } else {
            self.first_data_block + self.blocks_per_group * u64::from(group)
        };
        let last = if group + 1 == groups || flex_bg {
            self.last_fs_block
        } else {
            first + self.blocks_per_group - 1
        };
        (first, last)
    }

    /// The reference's `ext4_check_descriptors()` for one group: the block
    /// bitmap, the inode bitmap and the inode table lie inside the group
    /// and do not name the superblock or the descriptor table. `has_64bit`
    /// and `flex_bg` are the filesystem's INCOMPAT_64BIT and FLEX_BG.
    ///
    /// The kernel mounts read-write, so a pointer over the superblock or
    /// the descriptor table is refused as it is on a read-write mount of
    /// the reference (a read-only mount there tolerates it).
    pub fn check_group(
        &self,
        group: u32,
        groups: u32,
        has_64bit: bool,
        flex_bg: bool,
        gd: &Ext4GroupDesc,
    ) -> Result<(), (DescriptorPart, DescriptorFault, u64)> {
        let (first, last) = self.group_range(group, groups, flex_bg);
        let pointers = [
            (DescriptorPart::BlockBitmap, gd.block_bitmap(has_64bit), 1),
            (DescriptorPart::InodeBitmap, gd.inode_bitmap(has_64bit), 1),
            (DescriptorPart::InodeTable, gd.inode_table(has_64bit), self.itb_per_group),
        ];
        for (part, block, blocks) in pointers {
            if block == self.sb_block {
                return Err((part, DescriptorFault::OverlapsSuperblock, block));
            }
            if block > self.sb_block && block <= self.last_bg_block {
                return Err((part, DescriptorFault::OverlapsDescriptors, block));
            }
            // An end block past u64 is past the group as well.
            let outside = block < first
                || block
                    .checked_add(blocks.saturating_sub(1))
                    .map_or(true, |end_block| end_block > last);
            if outside {
                return Err((part, DescriptorFault::NotInGroup, block));
            }
        }
        Ok(())
    }
}

#[repr(C)]
pub struct Ext4FsState {
    /// feature compatibility flags
    pub feature_compat: u32,
    /// feature incompatibility flags
    pub feature_incompat: u32,
    /// read-only compatibility feature flags
    pub feature_ro_compat: u32,
    /// inode size
    pub inode_size: u16,
}

impl Ext4FsState {
    pub fn new() -> Self {
        Self {
            feature_compat: 0,
            feature_incompat: 0,
            feature_ro_compat: 0,
            inode_size: 256,
        }
    }

    /// Check if 64-bit is supported
    pub fn has_64bit(&self) -> bool {
        (self.feature_incompat & 0x80) != 0  // INCOMPAT_64BIT
    }

    /// Check if extents are supported
    pub fn has_extents(&self) -> bool {
        (self.feature_incompat & 0x40) != 0  // INCOMPAT_EXTENTS
    }

    /// Check if flex block groups are supported
    pub fn has_flex_bg(&self) -> bool {
        (self.feature_incompat & 0x200) != 0  // INCOMPAT_FLEX_BG
    }
}

impl Default for Ext4FsState {
    fn default() -> Self {
        Self::new()
    }
}
