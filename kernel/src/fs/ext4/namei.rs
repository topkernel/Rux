#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! ext4 inode operations (mkdir, create, unlink, rmdir)
//!
//! ext4 directory entry operations

use alloc::sync::Arc;
use alloc::vec::Vec;
use alloc::string::String;
use core::mem::size_of;

use crate::errno;
use crate::fs::bio::{self, BufferHead, BufferState};
use crate::fs::ext4::superblock::Ext4GroupDesc;
use crate::fs::ext4::inode::{Ext4Inode, Ext4InodeOnDisk};
use crate::fs::ext4::dir::file_type;
use crate::fs::ext4::allocator::BlockAllocator;

use super::Ext4FileSystem;

// ============================================================================
// Current transaction handle (single-core, no concurrency)
// ============================================================================

/// Per-task journal handle (R8-M3, NEW2 mechanism 3): the old GLOBAL slot
/// stored a pointer to a stack-local handle — on SMP one CPU clobbered
/// another's pointer, and jbd2_journal_dirty_metadata then raced (or
/// dereferenced a dead stack frame after the owner returned). The handle
/// now lives in Task, exactly like Linux task_struct::journal_info.
///
/// SAFETY discipline: set/clear bracket the owning syscall on the SAME
/// task; readers run in the same task's syscall context.
// (INV-EXT4-JHANDLE-1: the per-task journal-handle cell family — the
// handle pointer is stored by the SAME task that created the txn,
// lives on that task's stack for the enclosing ext4_* op, and the
// clear/get/take_pre_capture rows all run task-local; no cross-task
// aliasing exists by construction.)
pub(crate) fn set_current_handle(handle: *mut crate::fs::jbd2::Handle) {
    crate::fs::jbd2::jbd2_handle_set(handle);
}

/// Clear the current journal handle
pub(crate) fn clear_current_handle() {
    crate::fs::jbd2::jbd2_handle_clear();
}

/// Get the current journal handle, if any
pub(crate) fn get_current_handle() -> Option<*mut crate::fs::jbd2::Handle> {
    crate::fs::jbd2::jbd2_handle_get()
}

// ============================================================================
// Constants
// ============================================================================

/// Maximum link count for directories
pub const EXT4_LINK_MAX: u16 = 65000;

/// Inode mode bits
pub const S_IFMT: u16 = 0o170000;
pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;
pub const S_IFLNK: u16 = 0o120000;

/// Permission bits
pub const S_IRWXU: u16 = 0o0700;
pub const S_IRWXG: u16 = 0o0070;
pub const S_IRWXO: u16 = 0o0007;

// ============================================================================
// Helper functions for block I/O
// ============================================================================

/// Read a block into a Vec<u8>
pub(crate) fn read_block_to_vec(device: &'static crate::drivers::blkdev::GenDisk, blocknr: u64, block_size: usize) -> Result<Vec<u8>, i32> {
    let bh = bio::bread(device, blocknr).ok_or(errno::Errno::IOError.as_neg_i32())?;
    // SAFETY: bh is pinned by bread; the clone reads block_size bytes.
    let data = bio::bh_data(&bh).to_vec();
    bio::brelse(bh);
    Ok(data)
}

/// Write a Vec<u8> to a block
fn write_block_from_vec(device: &'static crate::drivers::blkdev::GenDisk, blocknr: u64, data: &[u8]) -> Result<(), i32> {
    // Full-block overwrite: fetch the buffer WITHOUT reading it from disk
    // (perf: the plain bread here read EVERY block it was about to
    // completely overwrite — a fresh dir block allocated by mkdir was
    // READ from disk first, one synchronous device round trip per create,
    // the ~3ms p6_mkdrmdir floor after the publication-drain fix. The
    // reference kernel never reads a block it is about to fully rewrite).
    // Partial writes still take the read path — they splice into existing
    // content. The buffer cache's block size is fixed at 4 KiB
    // (bio::get_block_cache), so >=4096 is full coverage.
    // SAFETY: getblk_overwrite returns a valid BufferHead (cached or
    // freshly created zeroed+dirty); the full-block copy below overwrites
    // every byte, so the never-read content never becomes observable.
    let full_block = data.len() >= 4096;
    let bh = if full_block {
        bio::getblk_overwrite(device, blocknr)
    } else {
        bio::bread(device, blocknr)
    }
    .ok_or(errno::Errno::IOError.as_neg_i32())?;

    // SAFETY: bh is pinned by bread/getblk_overwrite above; the manual
    // refactors of this body keep the same aliasing window as before
    // (bucket lock + pin).
    {
        // Copy data to buffer (the pinned bh's exclusive data window)
        let bh_data = crate::fs::edges::bh_data_mut(bh);
        let buf_len = bh_data.len().min(data.len());
        bh_data[0..buf_len].copy_from_slice(&data[0..buf_len]);

        // Mark dirty and sync
        bio::bh_set_state_bit(&bh, BufferState::BH_Dirty);

        // If a journal handle is active, register this buffer
        if let Some(handle) = crate::fs::edges::current_jbd2_handle() {
            let _ = crate::fs::edges::jbd2_dirty_metadata(handle, bh);
        }
    }

    let sync_res = bio::sync_dirty_buffer(bh);
    bio::brelse(bh);
    sync_res?;

    Ok(())
}

// ============================================================================
// Inode allocation
// ============================================================================

/// Find a suitable block group for new inode
///
/// Uses Orlov's allocator for directories to spread them across groups.
pub fn find_group_orlov(fs: &Ext4FileSystem, _parent: u32, is_dir: bool) -> Result<u32, i32> {
    let group_count = fs.group_count;
    let _inodes_per_group = fs.inodes_per_group;

    // Simple implementation: find first group with free inodes
    for group in 0..group_count {
        let free_inodes = get_group_free_inodes(fs, group)?;
        if free_inodes > 0 {
            return Ok(group);
        }
    }

    Err(errno::Errno::NoSpaceLeftOnDevice.as_neg_i32())
}

/// Get free inode count for a group
pub fn get_group_free_inodes(fs: &Ext4FileSystem, group: u32) -> Result<u32, i32> {
    let group_descs = fs.group_descs.lock();
    if group as usize >= group_descs.len() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }

    Ok(group_descs[group as usize].bg_free_inodes_count_lo as u32)
}

/// Allocate a new inode
///
/// # Arguments
/// * `fs` - Filesystem
/// * `dir` - Parent directory inode number
/// * `mode` - Mode for new inode
/// * `name` - Name for new entry
///
/// # Returns
/// * Ok((inode_number, inode)) on success
/// * Err(i32) on failure
pub fn ext4_new_inode(
    fs: &Ext4FileSystem,
    dir: u32,
    mode: u16,
    _name: &[u8],
) -> Result<(u32, Ext4InodeOnDisk), i32> {
    // Family a/b race closure (see free_inode's note): serialize the
    // inode-bitmap RMW below against every other bitmap mutator
    // (allocator.rs's InodeAllocator and namei's free_inode). Recursive
    // per task — creators already holding EXT4_BIG_LOCK re-enter freely.
    let _guard = super::EXT4_BIG_LOCK.lock();
    // Find suitable group
    let is_dir = (mode & S_IFMT) == S_IFDIR;
    let group = find_group_orlov(fs, dir, is_dir)?;
    crate::debug::fsw::note_new_inode();

    // Get group descriptor
    let inode_bitmap_block = {
        let group_descs = fs.group_descs.lock();
        group_descs[group as usize].bg_inode_bitmap_lo
    };
    let bitmap_data = {
        read_block_to_vec(fs.device, inode_bitmap_block as u64, fs.block_size as usize)?
    };

    // Find free inode in bitmap
    let inodes_per_group = fs.inodes_per_group as usize;
    let mut free_ino_in_group: usize = 0;
    let mut found = false;

    for byte_idx in 0..bitmap_data.len() {
        let byte = bitmap_data[byte_idx];
        if byte != 0xff {
            // Find first zero bit
            for bit in 0..8 {
                if (byte & (1 << bit)) == 0 {
                    free_ino_in_group = byte_idx * 8 + bit;
                    if free_ino_in_group < inodes_per_group {
                        found = true;
                        break;
                    }
                }
            }
            if found {
                break;
            }
        }
    }

    if !found || free_ino_in_group >= inodes_per_group {
        return Err(errno::Errno::NoSpaceLeftOnDevice.as_neg_i32());
    }

    // Calculate global inode number
    let ino = group * fs.inodes_per_group + free_ino_in_group as u32 + 1;

    // Mark inode as used in bitmap
    mark_inode_used(fs, group, free_ino_in_group, &bitmap_data, inode_bitmap_block as u64)?;

    // Create new inode
    let mut inode = Ext4InodeOnDisk::default();
    inode.i_mode = mode;
    inode.i_links_count = 1;
    // Inherit uid/gid from current process credentials.
    // Linux inode_init_owner() assigns current_fsuid()/current_fsgid() —
    // the EFFECTIVE filesystem ids, not the real ones. seteuid(nobody)
    // changes fsuid only; using the real uid made every file created by a
    // seteuid'd LTP test root-owned, so the creator then failed its own
    // open(O_CREAT|O_RDWR) with EACCES against the other-permission bits
    // (chmod03/utimes01 TBROK, and root-owned stale files that broke
    // tst_rmdir cleanup for later tests).
    let (uid, gid) = if let Some(task) = crate::sched::current() {
        let cred = { (*task).cred() };
        (cred.fsuid, cred.fsgid)
    } else {
        (0u32, 0u32)
    };
    // Both halves of the ids: an id above 65535 stored in the low half
    // alone names a different owner on the next read.
    inode.set_uid(uid);
    inode.set_gid(gid);
    inode.i_size = 0;
    inode.i_blocks = 0;
    // New regular files and directories are EXTENT-based (as in Linux
    // ext4_new_inode): EXT4_EXTENTS_FL plus an initialized EMPTY extent
    // header in i_block. Without the flag, fresh files took the indirect
    // path where every bulk allocation materializes block-by-block — a
    // 300MB fallocate (LTP tst_acquire_device's scratch device) wedged
    // the system; extent files get the unwritten-extent fast path (see
    // preallocate_unwritten_extents). Symlinks keep i_block for the
    // inline fast-target — they stay indirect.
    inode.i_flags = 0;
    if (mode & S_IFMT) == S_IFREG || (mode & S_IFMT) == S_IFDIR {
        inode.i_flags |= 0x80000; // EXT4_EXTENTS_FL
        use super::extent::{Ext4ExtentHeader, EXT4_EXT_MAGIC};
        let hdr = Ext4ExtentHeader {
            eh_magic: EXT4_EXT_MAGIC,
            eh_entries: 0,
            eh_max: 4, // (60 - 12) / 12 root inline entries
            eh_depth: 0,
            eh_generation: 0,
        };
        // SAFETY: i_block is a [u32; 15] = 60 bytes; a 12-byte header at
        // its start is in-bounds.
                    *crate::fs::ext4::extent::iblock_header_mut(&mut inode.i_block) = hdr;
        
    }
    // Fresh inodes are born "now" (wall-clock epoch seconds —
    // drivers::rtc::wall_secs), as in Linux's ext4_new_inode.
    let now = crate::drivers::rtc::wall_secs() as u32;
    inode.i_atime = now;
    inode.i_mtime = now;
    inode.i_ctime = now;

    // R109 (metadata_csum interop): with s_inode_size > 128, e2fsprogs
    // decides whether an inode carries the 16-bit checksum half
    // (i_checksum_hi at 0x82) by `i_extra_isize >= 4`. Leaving it 0
    // (Ext4InodeOnDisk::default) makes e2fsck VERIFY with the no-hi
    // formula — the hi bytes then count as DATA and EVERY kernel-
    // written inode fails its checksum (measured on fv6: mkfs-written
    // inodes ship extra=32 and verify; kernel-created ones ship 0 and
    // abort e2fsck/debugfs on the first read, and e2fsck -fy cascades
    // into clearing thousands of live inodes). Linux stamps
    // s_want_extra_isize (32) at create; same here.
    if fs.inode_size > 128 {
        inode.i_extra_isize = 32;
    }

    // Update group descriptor
    update_group_descriptor_inodes(fs, group, -1)?;
    // bg_itable_unused maintenance (reference ext4_mark_inode_used):
    // grow the group's initialized-table boundary when this claim crosses
    // it. The earlier R109 popcount refresh here (unused = ipg − used
    // bits) computed the boundary WRONG under churn — cleared bits inside
    // the initialized region shrank the popcount without moving the real
    // boundary, leaving bits set beyond the declared boundary and e2fsck
    // flagging every dirent that names one ("inode is in the unused
    // region of the inode table", 650 complaints per 3000-file create
    // loop). The reference maintains the count incrementally for exactly
    // this reason.
    {
        let allocator = super::allocator::InodeAllocator::new(fs);
        let _ = allocator.maintain_itable_unused(group as u64, free_ino_in_group as u64, true);
    }

    // Update superblock
    update_superblock_free_inodes(fs, -1)?;

    Ok((ino, inode))
}

/// Mark inode as used in bitmap
fn mark_inode_used(
    fs: &Ext4FileSystem,
    _group: u32,
    ino_in_group: usize,
    bitmap_data: &[u8],
    bitmap_block: u64,
) -> Result<(), i32> {
    let byte_idx = ino_in_group / 8;
    let bit_idx = ino_in_group % 8;

    // Create new bitmap with bit set
    let mut new_bitmap = bitmap_data.to_vec();
    new_bitmap[byte_idx] |= 1 << bit_idx;

    // Write bitmap back
    {
        write_block_from_vec(fs.device, bitmap_block, &new_bitmap)?;
    }

    // metadata_csum: refresh the inode bitmap csum in the group
    // descriptor (same discipline as the allocator's write_inode_bitmap;
    // this site bypasses the allocator helpers).
    if fs.metadata_csum {
        let size = (fs.inodes_per_group as usize) / 8;
        let c = super::csum::bitmap_csum(fs.csum_seed, &new_bitmap, size);
        if let Some(g) = super::allocator::group_of_bitmap(fs, bitmap_block, true) {
            let _ = super::allocator::set_bitmap_csum_in_gd(fs, g, true, c);
        }
    }

    Ok(())
}

/// Update the group's used-DIRECTORIES count (bg_used_dirs_count, family
/// a2 — see write_group_descriptor's publish note). Linux maintains this
/// in ext4_alloc_inode (+1 for S_ISDIR) and ext4_free_inode (-1); e2fsck
/// pass 5 recomputes it as the number of referenced directories per
/// group and repairs drift, so every alloc/free of a directory inode
/// must move it. The hi half stays 0 (ipg <= 65536 covers every real
/// geometry).
fn update_group_desc_used_dirs(fs: &Ext4FileSystem, group: u32, delta: i32) {
    {
        let mut group_descs = fs.group_descs.lock();
        if group as usize >= group_descs.len() {
            return;
        }
        let g = &mut group_descs[group as usize];
        if delta >= 0 {
            g.bg_used_dirs_count_lo = g.bg_used_dirs_count_lo.saturating_add(delta as u16);
        } else {
            g.bg_used_dirs_count_lo = g.bg_used_dirs_count_lo.saturating_sub((-delta) as u16);
        }
    }
    // Durability-deferred like the other GD counters (order-unconstrained;
    // a crash window here is the same e2fsck class as the free counts).
    let _ = write_group_descriptor(fs, group);
}

/// Update group descriptor free inode count
fn update_group_descriptor_inodes(fs: &Ext4FileSystem, group: u32, delta: i32) -> Result<(), i32> {
    {
        let mut group_descs = fs.group_descs.lock();
        if group as usize >= group_descs.len() {
            return Err(errno::Errno::InvalidArgument.as_neg_i32());
        }

        if delta < 0 {
            group_descs[group as usize].bg_free_inodes_count_lo =
                group_descs[group as usize].bg_free_inodes_count_lo.saturating_sub((-delta) as u16);
        } else {
            group_descs[group as usize].bg_free_inodes_count_lo =
                group_descs[group as usize].bg_free_inodes_count_lo.saturating_add(delta as u16);
        }
    }

    // Write group descriptor to disk
    write_group_descriptor(fs, group)?;

    Ok(())
}

/// Update superblock free inode count
// (INV-EXT4-SBINFO-1: the in-memory sb_info box is installed once at
// mount and lives for the mount (the INV-EXT4-GLOBALFS provenance);
// its counters are mutated under the EXT4_BIG_LOCK by these metadata
// ops. The on-disk superblock update below rides the bread pin
// (INV-BIO-BH).)
fn update_superblock_free_inodes(fs: &Ext4FileSystem, delta: i32) -> Result<(), i32> {
    // Update in-memory sb_info
    let sb_info_ptr = fs.sb_info.as_ref().map(|x| x.as_ref() as *const super::superblock::Ext4SuperBlockInfo);
    if let Some(sb_info_ptr) = sb_info_ptr {
        // sb_info is valid once filesystem is initialized
        {
            let sb_info =
                crate::fs::edges::raw_mut(sb_info_ptr as *mut super::superblock::Ext4SuperBlockInfo);
            if delta < 0 {
                sb_info.s_free_inodes_count =
                    sb_info.s_free_inodes_count.saturating_sub((-delta) as u32);
            } else {
                sb_info.s_free_inodes_count =
                    sb_info.s_free_inodes_count.saturating_add(delta as u32);
            }
        }
    }

    // Write to on-disk superblock
    // s_free_inodes_count is at offset 16 within the superblock
    // fs.device is a valid GenDisk pointer for the mounted ext4 filesystem; bio::bread returns valid BufferHeads and block numbers are bounds-checked.
    {
        let sb_block = if fs.block_size == 1024 { 1u64 } else { 0u64 };
        let bh = bio::bread(fs.device, sb_block)
            .ok_or(errno::Errno::IOError.as_neg_i32())?;

        let data = bio::bh_data_mut(&bh);
        let sb_start = if fs.block_size == 1024 { 0usize } else { 1024usize };
        let k = (sb_start + 16) / 4;

        let current = crate::fs::edges::volatile_read_at(data.as_mut_ptr() as *const u32, k);
        crate::fs::edges::volatile_write_at(data.as_mut_ptr() as *mut u32, k, (current as i32 + delta) as u32);

        // F4-R2 (leg-31, f4-ext4-route-map.md route 2): the free-inode
        // COUNTER is durability-deferred, not inline-synced. A counter is
        // order-unconstrained (a crash leaves a stale count — an
        // e2fsck-class inconsistency, the same class a write-back mount of
        // the reference kernel tolerates); the identity-carrying blocks of
        // an allocation (inode table, bitmaps) keep their inline syncs, so
        // the ghost-empty-file publication order is untouched.
        // Persistence happens at the standing drain points (fsync /
        // sync_buffers, eviction of the dirty buffer).
        // metadata_csum: re-seal the superblock checksum (see the
        // allocator's update_superblock_free_blocks).
        if fs.metadata_csum {
            let data: &mut [u8] = bio::bh_data_mut(&bh);
            super::csum::superblock_csum_set(&mut data[sb_start..sb_start + 1024]);
        }
        bio::bh_set_state_bit(&bh, BufferState::BH_Dirty);
        // Family b (ext4-corrupt lane): register with the current handle so
        // the free-inode counter persists at this op's commit together with
        // the inode bitmap / inode table it describes (see the allocator's
        // write_block_bitmap note).
        if let Some(handle) = crate::fs::edges::current_jbd2_handle() {
            let _ = crate::fs::edges::jbd2_dirty_metadata(handle, bh);
        }
        bio::brelse(bh);
    }

    Ok(())
}

/// Write group descriptor to disk
fn write_group_descriptor(fs: &Ext4FileSystem, group: u32) -> Result<(), i32> {
    let gd = {
        let group_descs = fs.group_descs.lock();
        if group as usize >= group_descs.len() {
            return Err(errno::Errno::InvalidArgument.as_neg_i32());
        }
        *group_descs[group as usize]
    };

    // Calculate descriptor table location
    let desc_per_block = fs.block_size / fs.desc_size as u32;
    let desc_block = fs.sb_info.as_ref()
        .map(|sb| sb.s_first_data_block + 1 + group / desc_per_block)
        .unwrap_or(1);
    let desc_offset = (group % desc_per_block) as usize;

    // Read descriptor block
    let mut block_data = {
        read_block_to_vec(fs.device, desc_block as u64, fs.block_size as usize)?
    };

    // Publish ONLY the fields this module owns — the free-inode counts
    // — with a read-modify-write of the on-disk descriptor (cr2 review).
    // The previous implementation serialized the WHOLE in-memory
    // Ext4GroupDesc over the slot. The in-memory copy is a mount-time
    // view: set_bitmap_csum_in_gd and the allocator's free-block counter
    // updates write the DISK copy directly (never the in-memory struct),
    // so the full-struct overlay reverted a freshly written bitmap
    // checksum (and stale free-block counters) moments after it landed —
    // the image stayed kernel-self-consistent (the next mount verifies
    // only bg_checksum) but e2fsck, which recomputes bitmap checksums,
    // reported mismatches on every group that had seen an inode
    // alloc/free.
    let offset = desc_offset * fs.desc_size as usize;
    let desc_size = fs.desc_size as usize;
    if offset + desc_size > block_data.len() {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    block_data[offset + 14..offset + 16]
        .copy_from_slice(&gd.bg_free_inodes_count_lo.to_le_bytes());
    // bg_free_inodes_count_hi (64-bit descriptors only).
    if desc_size >= 0x2E + 2 {
        block_data[offset + 0x2E..offset + 0x30]
            .copy_from_slice(&gd.bg_free_inodes_count_hi.to_le_bytes());
    }
    // bg_used_dirs_count (family a2, ext4-corrupt lane): publish the
    // directories count too — e2fsck pass 5 validates it against the
    // dirs actually reachable from the root ("Group N directory count
    // wrong (2, counted=1951)"); the kernel never maintained it, so
    // every cooked image carried mkfs's initial value. Layout: lo at
    // 0x10, hi at 0x30 (u16 each, desc_size >= 64 for the hi half).
    block_data[offset + 0x10..offset + 0x12]
        .copy_from_slice(&gd.bg_used_dirs_count_lo.to_le_bytes());
    if desc_size >= 0x32 {
        block_data[offset + 0x30..offset + 0x32]
            .copy_from_slice(&gd.bg_used_dirs_count_hi.to_le_bytes());
    }

    // metadata_csum: this descriptor was just rewritten — re-seal its
    // bg_checksum over the final content (the read path verifies it at
    // every mount; the cook lineage boots writable /data persistently).
    if fs.metadata_csum {
        super::csum::group_desc_csum_set(
            fs.csum_seed,
            group,
            &mut block_data[offset..offset + fs.desc_size as usize],
        );
    }

    // Write back
    {
        write_block_from_vec(fs.device, desc_block as u64, &block_data)?;
    }

    Ok(())
}

// ============================================================================
// Directory entry operations
// ============================================================================

/// Get block number from directory inode, supporting both extents and direct blocks
pub(crate) fn get_dir_block_nr(fs: &Ext4FileSystem, dir: &Ext4InodeOnDisk, block_idx: u64) -> Result<u64, i32> {
    // Check if using extents
    if (dir.i_flags & 0x80000) != 0 {
        // Use extent tree
        super::extent::ext4_ext_get_block(fs, &dir.i_block, block_idx)
    } else {
        // Use direct/indirect blocks
        if block_idx < 12 {
            Ok(dir.i_block[block_idx as usize] as u64)
        } else {
            // TODO: Handle indirect blocks
            Err(errno::Errno::InvalidArgument.as_neg_i32())
        }
    }
}

/// Add entry to directory
///
/// # Arguments
/// * `fs` - Filesystem
/// * `dir_ino` - Directory inode number
/// * `name` - Entry name
/// * `new_ino` - New entry's inode number
/// * `file_type` - File type (1=file, 2=dir, etc.)
///
/// # Returns
/// * Ok(()) on success
/// * Err(i32) on failure
pub fn ext4_add_entry(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    new_ino: u32,
    file_type: u8,
) -> Result<(), i32> {
    // Serialize against every other entry mutation (see ENTRY_MUTEX).
    let _entry_guard = ENTRY_MUTEX.guard();
    ext4_add_entry_locked(fs, dir_ino, name, new_ino, file_type)
}

/// Unlocked body of ext4_add_entry — caller holds ENTRY_MUTEX.
fn ext4_add_entry_locked(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    new_ino: u32,
    file_type: u8,
) -> Result<(), i32> {
    // Dir-blocks memo soundness (23rd): this mutation can change the
    // parent's block list or size — purge first so no reader can be
    // served the pre-mutation list.
    fs.dir_blocks_purge(dir_ino);
    // Read directory inode (mutable: the conversion path sets
    // EXT4_INDEX_FL on the local copy and persists it via the block
    // attach's single inode write).
    let mut dir = super::inode::read_inode(fs, dir_ino)?;

    // htree-indexed directory: insert through the dx tree (reference
    // __ext4_add_entry → ext4_dx_add_entry). A corrupt index falls back
    // to the linear scan and clears the flag (the reference's
    // dx_fallback contract; metadata_csum mounts are refused at mount,
    // so the fallback is always available here).
    if dir.i_flags & super::features::EXT4_INDEX_FL != 0 {
        match super::htree_write::ext4_dx_add_entry(fs, dir_ino, &mut dir, name, new_ino, file_type) {
            Ok(()) => return Ok(()),
            Err(super::htree_write::ERR_BAD_DX_DIR) => {
                let mut d2 = dir;
                d2.i_flags &= !super::features::EXT4_INDEX_FL;
                super::inode::write_inode_disk(fs, dir_ino, &d2)?;
                // fall through to the linear scan with the fresh inode
            }
            Err(e) => return Err(e),
        }
    }

    // Read directory data blocks
    let block_size = fs.block_size as usize;
    let dir_size = dir.i_size as usize;

    // metadata_csum dir blocks reserve the final 12 bytes of every block
    // for the checksum tail (struct ext4_dir_entry_tail); entry placement
    // must stay short of it (reference geometry: the dirent chain ends at
    // block_size - tail_reserve).
    let tail_reserve = if fs.metadata_csum {
        super::csum::DIR_TAIL_SIZE
    } else {
        0
    };

    // Calculate number of blocks
    let num_blocks = if block_size > 0 {
        (dir_size + block_size - 1) / block_size
    } else {
        0
    };

    // Iterate through directory blocks looking for space — TAIL BLOCK
    // FIRST, and the space SEARCH runs in place on the cached buffer.
    //
    // Scan order (perf, p6_mkdrmdir anatomy): free space in a directory
    // under churn is overwhelmingly in the LAST block (appends grow the
    // tail; a fresh delete frees the slot it just appended). A forward
    // scan made every mkdir/rmdir/create walk the whole directory — the
    // pbench tree's ~63 blocks at ~50us/block (4 KiB read + clone + parse
    // per block) was the 3-4ms residual floor after the publication-drain
    // fix. Any slot is a correct host (the on-disk format does not prefer
    // one), so trying the tail first only changes which slot wins.
    //
    // In-place search (no b_data.clone() per scanned block): the clone
    // was a 4 KiB kernel-heap alloc + copy per block per operation —
    // 60+ allocs per create into a large directory. Only the block that
    // actually hosts the entry is cloned (for the mutation below).
    for block_idx in (0..num_blocks as u64).rev() {
        let block_nr = match get_dir_block_nr(fs, &dir, block_idx) {
            Ok(nr) => nr,
            Err(_) => {
                continue;
            }
        };

        if block_nr == 0 {
            continue;
        }

        // Try to find space in this block, in place. metadata_csum blocks
        // reserve the final 12 bytes for the dir tail; entry placement must
        // stay short of it. (Declared before the loop — the fresh-block path
        // below shares it.)
        let found = {
            let bh = bio::bread(fs.device, block_nr)
                .ok_or(errno::Errno::IOError.as_neg_i32())?;
            let hit = find_entry_space(bio::bh_data(&bh), name.len(), block_size, tail_reserve)
                .map(|off| (off, bio::bh_data(&bh).to_vec()));
            bio::brelse(bh);
            hit
        };
        if let Some((offset, block_data)) = found {
            // Found space, create entry. add_entry_to_block now reports
            // "no space" (Err) when the selected slot cannot host the
            // entry (e.g. a live entry whose slack is exactly the used
            // length); on that, try the NEXT block instead of returning
            // a success that never linked anything (oh-svc cook bug).
            let mut new_block = block_data;
            match add_entry_to_block(
                &mut new_block,
                offset,
                name,
                new_ino,
                file_type,
                block_size,
                tail_reserve,
            ) {
                Ok(()) => {
                    // metadata_csum: finalize the dir block's checksum tail.
                    dir_block_seal(fs, dir_ino, &mut new_block);
                    // Write block back — ORDERED: everything this entry publishes
                    // (the new inode's table block, bitmaps, data blocks) is
                    // persisted BEFORE the entry block itself.
                    // same contract as write_block_from_vec.
                    write_entry_block_ordered(fs, block_nr, &new_block)?;

                    return Ok(());
                }
                Err(_) => {
                    // Fall through to the next block / fresh allocation.
                }
            }
        }
    }

    // No space in existing blocks. Reference __ext4_add_entry: when the
    // directory is still a single block and the dir_index feature is on,
    // this growth is the CONVERSION point (make_indexed_dir) — the dir
    // becomes indexed and the entry lands through the dx tree.
    if num_blocks == 1
        && !fs.metadata_csum
        && super::htree_write::sb_has_dir_index(fs)
    {
        return super::htree_write::make_indexed_dir(
            fs, dir_ino, &mut dir, name, new_ino, file_type,
        );
    }

    // No space in existing blocks, allocate new block
    let allocator = BlockAllocator::new(fs);
    let goal_group = (dir_ino / fs.inodes_per_group).min(fs.group_count - 1);
    let new_block_nr = allocator.alloc_block(goal_group)?;

    // Create new block with entry
    let mut new_block = alloc::vec![0u8; block_size];
    create_initial_entry(&mut new_block, name, new_ino, file_type, block_size, tail_reserve);
    // metadata_csum: finalize the fresh dir block's checksum tail.
    dir_block_seal(fs, dir_ino, &mut new_block);

    // Write new block — ORDERED (see the in-place path above): the freshly
    // allocated block's bitmap bit persists before the entry that names it.
    // same contract as write_block_from_vec.
    write_entry_block_ordered(fs, new_block_nr, &new_block)?;

    // Update directory inode to reference new block
    add_block_to_inode(fs, dir_ino, &mut dir, new_block_nr)?;

    Ok(())
}

/// metadata_csum: finalize a directory block with its checksum tail
/// (struct ext4_dir_entry_tail, 12 bytes at the block end). Reference
/// geometry (cr2 review, verified against mke2fs 1.47.2 + e2fsck):
///
/// - the dirent chain must END at block_size - 12; the tail lives inside
///   the last entry's rec_len slack. Chains that end past that (blocks
///   written by the earlier 8-byte-tail model, fresh blocks whose first
///   entry claims the whole block) are normalized here by truncating the
///   last entry to end at the tail — the truncated bytes were slack or
///   the old tail, never live entry data;
/// - the checksum seed chains i_generation after the inode number
///   (e2fsprogs ext2fs_dirent_csum: crc32c(crc32c(seed, ino), gen)) —
///   the ino-only seed produced tails e2fsck rejects;
/// - the tail carries the markers det_rec_len=12 / det_name_len=0xDE00
///   that get_dirent_tail requires — markerless tails read as "no
///   checksum".
///
/// Call on every finalized dir block immediately before its write.
pub(crate) fn dir_block_seal(fs: &Ext4FileSystem, dir_ino: u32, block_data: &mut [u8]) {
    if !fs.metadata_csum {
        return;
    }
    let n = block_data.len();
    if n < super::csum::DIR_TAIL_SIZE + 8 {
        return;
    }
    let tail_start = n - super::csum::DIR_TAIL_SIZE;

    // Normalize the chain to end at tail_start. Walk rec_len links over
    // the whole block; entries never legitimately cross tail_start.
    let mut off = 0usize;
    let mut last = 0usize;
    while off + 8 <= n {
        let rec = u16::from_le_bytes([block_data[off + 4], block_data[off + 5]]) as usize;
        if rec < 8 || off + rec > n {
            break;
        }
        last = off;
        off += rec;
    }
    if off != tail_start && last < tail_start && tail_start - last >= 8 {
        let rec = (tail_start - last) as u16;
        block_data[last + 4..last + 6].copy_from_slice(&rec.to_le_bytes());
    }

    // Seed = crc32c(crc32c(fs seed, dir ino), i_generation) — read the
    // generation from the on-disk inode (e2fsck seeds with the stored
    // value, which is 0 for freshly created inodes but bumped on inode
    // reuse by the reference kernel).
    let generation = super::inode::read_inode(fs, dir_ino)
        .map(|i| i.i_generation)
        .unwrap_or(0);
    let seed = super::csum::dir_csum_seed(fs.csum_seed, dir_ino, generation);
    super::csum::dir_block_csum_set(seed, block_data);
}

/// INV-EXT4-ENTRY-ORDER: an entry mutation (create, mkdir, mknod,
/// symlink, link, unlink, rmdir, rename) runs under EXT4_BIG_LOCK. Its
/// body takes ENTRY_MUTEX, and further in the block and inode allocators
/// take the big lock again: that second take has to be a re-entry. A
/// caller that arrives without the big lock inverts the order to
/// ENTRY_MUTEX -> EXT4_BIG_LOCK and deadlocks against the creators on the
/// VFS path, which hold the big lock and queue on ENTRY_MUTEX (the
/// persistent log thread's `ext4::create_file` did exactly that, and two
/// boots out of two parked the whole system behind it). Checked where the
/// invariant is used; compiled out of release builds.
fn assert_entry_runs_under_big_lock() {
    debug_assert!(
        super::EXT4_BIG_LOCK.is_held_by(crate::process::current_pid()),
        "ext4 entry mutation entered without EXT4_BIG_LOCK: the entry mutex would be taken before the big lock"
    );
}

/// Serializes directory-entry mutations (add / delete / rename).
///
/// Leg-29A: ext4 dir blocks are read-clone-modify-write with no
/// per-inode lock — two CPUs creating (or deleting) entries in the SAME
/// directory both cloned the block, found the SAME free space, split
/// the same entry and wrote the whole block back; the loser's write
/// clobbered the winner's, and the interleaved rec_len chain landed
/// past the block end, panicking add_entry_to_block ("range end index
/// 4139 out of range for slice of length 4096", namei.rs split write)
/// on 5/5 provisioning-heavy boots (sc308, sc310 pre-date this fix).
/// One global sleeping mutex is coarse but correct: entry mutations
/// are rare next to data I/O, and the lock is leaf-level in the lock
/// order (journal / buffer locks are taken INSIDE, never the reverse).
static ENTRY_MUTEX: crate::sync::semaphore::Mutex =
    crate::sync::semaphore::Mutex::new();

/// Find space for new entry in directory block
///
/// Checks both free space within existing entries and deleted entries
/// (inode==0) that can be reused.
/// Leg-56B Option A: inline u64-chunk equality for short names — no
/// memcmp call. Full-width chunk equality is endian-independent (both
/// sides are read as raw little-endian u64s and compared for EQUALITY,
/// which is order-independent); only the sub-8-byte tail is per-byte.
/// Both slices must have equal len (callers length-check first).
#[inline]
fn name_chunks_eq(a: &[u8], b: &[u8]) -> bool {
    debug_assert_eq!(a.len(), b.len());
    let len = a.len();
    let mut i = 0usize;
    // Full 8-byte chunks.
    while i + 8 <= len {
        let x = u64::from_le_bytes(a[i..i + 8].try_into().unwrap());
        let y = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        if x != y {
            return false;
        }
        i += 8;
    }
    // Tail (0-7 bytes).
    while i < len {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Scan one directory block (in place, no copy) for an entry whose name
/// equals `name`. Returns (offset, ino) on hit. Shared by the linear
/// lookup paths (find_dir_entry and friends).
fn scan_dir_block_for_name(block_data: &[u8], name: &[u8], block_size: usize) -> Option<(usize, u32)> {
    let mut offset = 0;
    while offset + 8 <= block_size {
        let rec_len = u16::from_le_bytes([
            block_data[offset + 4],
            block_data[offset + 5],
        ]);

        if rec_len == 0 {
            break;
        }

        let ino = u32::from_le_bytes([
            block_data[offset],
            block_data[offset + 1],
            block_data[offset + 2],
            block_data[offset + 3],
        ]);

        if ino == 0 {
            offset += rec_len as usize;
            continue;
        }

        let entry_name_len = block_data[offset + 6] as usize;

        // Compare name. Leg-56B Option A (perf-report 8.10.27): the
        // entry loop's per-candidate cost was a memcmp CALL per entry
        // (the grind's memcmp/bcmp page share) — most entries mismatch
        // in the first 8 bytes, so compare full u64 chunks inline
        // first (equality of full-width chunks is endian-independent:
        // both sides read the same order) and only byte-compare the
        // 0-7 byte tail. Names are 8-20 bytes in the load-phase shape;
        // the call+prologue was a third of the compare cost.
        if entry_name_len == name.len() && offset + 8 + entry_name_len <= block_data.len() {
            let entry_name = &block_data[offset + 8..offset + 8 + entry_name_len];
            if name_chunks_eq(entry_name, name) {
                return Some((offset, ino));
            }
        }

        offset += rec_len as usize;
    }
    None
}

pub(crate) fn find_entry_space(
    block_data: &[u8],
    name_len: usize,
    block_size: usize,
    tail_reserve: usize,
) -> Option<usize> {
    let mut offset = 0usize;
    let required_len = ((8 + name_len + 3) & !3) as u16; // Align to 4 bytes

    while offset + 8 <= block_size {
        let rec_len = u16::from_le_bytes([block_data[offset + 4], block_data[offset + 5]]);

        if rec_len == 0 || rec_len < 8 {
            break;
        }
        // Corrupt/oversized record: an entry may never claim space past
        // the block end. Treat as no-space (the caller falls through to
        // allocating a fresh block) instead of splitting past 4096 and
        // panicking the kernel.
        if offset + rec_len as usize > block_size {
            break;
        }

        // Check if this is a deleted/unused entry (inode == 0)
        let ino = u32::from_le_bytes([
            block_data[offset],
            block_data[offset + 1],
            block_data[offset + 2],
            block_data[offset + 3],
        ]);

        if ino == 0 {
            // Deleted entry — can reuse if large enough
            if rec_len >= required_len {
                // metadata_csum dir blocks reserve the final 12 bytes for
                // the checksum tail (struct ext4_dir_entry_tail), covered
                // by the last entry's rec_len. A deleted slot whose span
                // reaches the block end can only host the new entry when
                // the entry's own span stays short of the tail — and the
                // tail is re-derived by dir_block_seal after the write.
                // (The old 8-byte reserve let a short entry land with its
                // name bytes inside the 12-byte tail region.)
                if offset + required_len as usize <= block_size - tail_reserve {
                    return Some(offset);
                }
                return None;
            }
        } else {
            let name_len_entry = block_data[offset + 6] as usize;
            let used_len = ((8 + name_len_entry + 3) & !3) as u16;

            // Check if there's space in this entry
            if rec_len >= used_len + required_len {
                return Some(offset);
            }
        }

        offset += rec_len as usize;
    }

    None
}

/// Add entry to directory block at given offset
///
/// Returns Err(ENOSPC-shaped) when the slot cannot host the entry, so the
/// caller can fall through to the next block / a fresh block instead of
/// reporting a successful link that was never written.
///
/// Deleted-slot reuse (oh-svc cook lineage bug, 2026-10-31): when
/// find_entry_space hands us an inode-0 slot (an unlinked entry — e.g.
/// slots cleared by host-side e2fsck on the cooked userdata image), the
/// slot's full rec_len is free space; the stale name_len of the dead
/// entry is NOT a live prefix. The old code always treated the slot as a
/// live entry: with rec_len == used_len(stale name_len) it took the
/// early `return` WITHOUT writing anything, while the caller still
/// returned Ok(()) — mkdir "succeeded", the allocated inode was never
/// linked, and every later lookup of the name saw the dead entry and
/// failed with ENOENT (the whole OH first-boot /data population
/// silently no-oped).
pub(crate) fn add_entry_to_block(
    block_data: &mut [u8],
    offset: usize,
    name: &[u8],
    ino: u32,
    file_type: u8,
    block_size: usize,
    tail_reserve: usize,
) -> Result<(), i32> {
    // Entries may never place bytes inside the reserved tail region
    // (metadata_csum: last 12 bytes; 0 otherwise). Slots selected by
    // find_entry_space already respect this; the bound here also covers
    // legacy-geometry blocks whose last entry spans into the region.
    let usable_end = block_size - tail_reserve;
    let rec_len = u16::from_le_bytes([block_data[offset + 4], block_data[offset + 5]]) as usize;
    let slot_ino = u32::from_le_bytes([
        block_data[offset],
        block_data[offset + 1],
        block_data[offset + 2],
        block_data[offset + 3],
    ]);

    // Space the new entry itself needs (4-byte aligned, min 8).
    let required_len = (8 + name.len() + 3) & !3;
    if required_len > block_size || offset + required_len > usable_end {
        return Err(errno::Errno::NoSpaceLeftOnDevice.as_neg_i32());
    }

    let (new_offset, new_rec_len) = if slot_ino == 0 {
        // Deleted entry: the WHOLE rec_len is free. Replace in place.
        (offset, rec_len)
    } else {
        // Live entry: split off its slack.
        let existing_name_len = block_data[offset + 6] as usize;
        let used_len = (8 + existing_name_len + 3) & !3;
        if rec_len <= used_len || rec_len - used_len < required_len {
            // find_entry_space should never select such a slot for a live
            // entry; if it does, report no-space instead of a silent no-op.
            return Err(errno::Errno::NoSpaceLeftOnDevice.as_neg_i32());
        }
        // Shrink the existing entry to its used length.
        let used_bytes = (used_len as u16).to_le_bytes();
        block_data[offset + 4] = used_bytes[0];
        block_data[offset + 5] = used_bytes[1];
        (offset + used_len, rec_len - used_len)
    };

    if new_offset + new_rec_len > usable_end {
        return Err(errno::Errno::NoSpaceLeftOnDevice.as_neg_i32());
    }

    // If the slack after the new entry can host a MINIMAL record, leave it
    // as a free (inode-0) tail entry like ext4 does; otherwise fold the
    // remainder into the new entry's rec_len. The minimum on-disk record
    // is EXT2_DIR_REC_LEN(1) = 12 bytes — an 8-byte header-only leftover
    // is rejected by e2fsck's parse ("directory corrupted", rec_len <
    // 12) and by Linux's htree walk: every dirent slot, live or free,
    // must be >= 12 bytes (ext4 never leaves 8-byte holes; the split in
    // ext4_find_dest_de folds slack < 12 into the entry's rec_len).
    // Cook evidence (c8/cook6, deterministic across cooks): dir block 0
    // offsets 44/4076 read as "目录已损坏 Salvage?" — both were 8-byte
    // inode-0 holes left by this split.
    let write_rec_len = if new_rec_len - required_len >= 12 {
        required_len
    } else {
        new_rec_len
    };

    // Write inode number
    let ino_bytes = ino.to_le_bytes();
    block_data[new_offset..new_offset + 4].copy_from_slice(&ino_bytes);

    // Write record length
    let rec_bytes = (write_rec_len as u16).to_le_bytes();
    block_data[new_offset + 4] = rec_bytes[0];
    block_data[new_offset + 5] = rec_bytes[1];

    // Write name length
    block_data[new_offset + 6] = name.len() as u8;

    // Write file type
    block_data[new_offset + 7] = file_type;

    // Write name
    block_data[new_offset + 8..new_offset + 8 + name.len()].copy_from_slice(name);

    // Free tail entry for the remainder, if any.
    let tail_offset = new_offset + write_rec_len;
    if new_rec_len > write_rec_len {
        let tail_rec = (new_rec_len - write_rec_len) as u16;
        let tail_bytes = tail_rec.to_le_bytes();
        block_data[tail_offset..tail_offset + 4].copy_from_slice(&0u32.to_le_bytes());
        block_data[tail_offset + 4] = tail_bytes[0];
        block_data[tail_offset + 5] = tail_bytes[1];
        block_data[tail_offset + 6] = 0;
        block_data[tail_offset + 7] = 0;
    }

    Ok(())
}

/// Crash-safe ordering for directory-entry writes (deferred form).
///
/// ROOT CAUSE CONTEXT (the "ghost empty file" after non-clean shutdown):
/// while a journal handle is active, bio::sync_dirty_buffer defers EVERY
/// write into the buffer cache. Op-level durability points (hash-order
/// sync_buffers, cache eviction, the commit fast path) then drain those
/// buffers in orders unrelated to the operation's logic, and a crash
/// mid-drain could persist a parent directory's entry block — the block
/// that PUBLISHES a freshly created inode — before that inode's table
/// block, bitmaps, or data. After the reboot the path resolves to the
/// inode slot's STALE contents (the ghost).
///
/// The original fix (ae288274) ran a synchronous barrier on EVERY entry
/// publication: flush the transaction's registered buffers, flush every
/// other dirty buffer of the device, then write and sync the entry block
/// last. Crash-safe, but 4-8 synchronous virtio round trips per
/// creat/mkdir/link/unlink — any workload that creates or removes a few
/// hundred files (LTP creat05/fork09 open 1021 in setup) blew the 30s
/// per-test wall clock just crawling through the I/O.
///
/// This deferred form keeps the SAME ordering guarantee without the
/// per-op I/O: the create-side operation brackets itself with a PRE
/// capture window (begin_pre_capture right after journal_start), so
/// every block IT dirties is recorded on the handle, and at the entry
/// write that list becomes the publication's `pre` set — an exact
/// snapshot of the operation's own metadata at O(own blocks) cost (the
/// intermediate version snapshotted the WHOLE device dirty set: correct
/// as a superset, but O(cache) per op with O(N)-growing pre sets across
/// un-drained create loops, which still pushed creat05 over the cap).
/// The entry block is written into the buffer cache as usual. Every
/// durability point (fsync/sync, the forced jbd2 commit, eviction of an
/// order-constrained buffer) first drains the queue in append order,
/// pre blocks before entry blocks before post blocks (see the design
/// comment in bio.rs). A crash between drains leaves either "no entry"
/// (operation never persisted) or "entry + fully initialized inode".
///
/// Without an active journal handle nothing is deferred (every metadata
/// write already syncs itself in logical order), so no publication is
/// created — the capture window, if one was armed, is simply discarded.
fn defer_entry_publication(fs: &Ext4FileSystem, entry_blocknr: u64) -> u64 {
    // get_current_handle is task-local and null-safe; the handle lives
    // on this task's stack for the enclosing ext4_* operation (INV-EXT4-
    // JHANDLE-1) — take_pre_capture mutates capture state owned by this
    // task (us) and returns exactly the blocks this operation dirtied
    // since the window was armed.
    let handle_ptr = match crate::fs::edges::current_jbd2_handle() {
        Some(p) => p,
        None => return 0,
    };
    let pre: alloc::vec::Vec<u64> =
        crate::fs::edges::raw_mut(handle_ptr).take_pre_capture();
    bio::publication_defer(fs.device, &pre, entry_blocknr)
}

/// Write a directory-entry block with crash-safe ordering (deferred):
/// snapshot the publication dependencies, write the block into the
/// buffer cache, and record the publication. Persistence happens in
/// order at the next drain point.
///
/// Same contract as write_block_from_vec (valid device, blocknr).
pub(crate) fn write_entry_block_ordered(
    fs: &Ext4FileSystem,
    blocknr: u64,
    data: &[u8],
) -> Result<(), i32> {
    // fs is the enclosing filesystem; blocknr is the block about
    // to be written.
    defer_entry_publication(fs, blocknr);
    // SAFETY: fs.device is a valid GenDisk pointer; write_block_from_vec
    // handles the buffer lifecycle. Under a journal handle its sync is
    // deferred (the entry block stays dirty until a drain point); without
    // one it syncs inline — last write of the operation either way.
    { write_block_from_vec(fs.device, blocknr, data) }
}

/// Create initial entry in empty block
fn create_initial_entry(
    block_data: &mut [u8],
    name: &[u8],
    ino: u32,
    file_type: u8,
    block_size: usize,
    tail_reserve: usize,
) {
    let _entry_len = ((8 + name.len() + 3) & !3) as u16;
    // The first (and only) entry covers the dirent area. With
    // metadata_csum the final 12 bytes belong to the dir tail
    // (reference geometry: chain ends at block_size - tail_reserve).
    // dir_block_seal's normalization also enforces this, but building
    // the block correctly up front keeps the chain well-formed before
    // the seal walk runs.
    let rec_len = (block_size - tail_reserve) as u16;

    // Write inode number
    let ino_bytes = ino.to_le_bytes();
    block_data[0..4].copy_from_slice(&ino_bytes);

    // Write record length (entire block)
    let rec_bytes = rec_len.to_le_bytes();
    block_data[4] = rec_bytes[0];
    block_data[5] = rec_bytes[1];

    // Write name length
    block_data[6] = name.len() as u8;

    // Write file type
    block_data[7] = file_type;

    // Write name
    block_data[8..8 + name.len()].copy_from_slice(name);
}

/// Add block to inode's block list
pub(crate) fn add_block_to_inode(
    fs: &Ext4FileSystem,
    ino: u32,
    // MUTABLE: the caller's inode snapshot is updated in place (i_size,
    // i_blocks, extent/i_block) so subsequent block lookups in the same
    // operation resolve the newly attached block. The old copy-based
    // version left the caller stale — the htree writer then recomputed a
    // colliding logical index and, worse, resolved its own leaf's logical
    // block to 0 through the stale snapshot and wrote a directory leaf
    // over device block 0 (primary superblock) — data corruption.
    inode: &mut Ext4InodeOnDisk,
    block_nr: u64,
) -> Result<(), i32> {
    let block_size = fs.block_size;

    // Check if using extents
    if (inode.i_flags & 0x80000) != 0 {
        return add_block_to_inode_extent(fs, ino, inode, block_nr, block_size);
    }

    // Direct/indirect block mode: find free slot in i_block array
    for i in 0..12 {
        if inode.i_block[i] == 0 {
            inode.i_block[i] = block_nr as u32;
            inode.i_size += block_size;
            inode.i_blocks += (block_size / 512) as u32;

            super::inode::write_inode_disk(fs, ino, inode)?;
            return Ok(());
        }
    }

    // Need to use indirect blocks - for now, return error
    Err(errno::Errno::NoSpaceLeftOnDevice.as_neg_i32())
}

/// Add block to an extent-based inode by extending the extent tree.
///
/// Appends through the multi-level tree engine (ext4_ext_append): merge
/// with the last extent when physically contiguous, else a new entry —
/// in the inline root while it fits, in external nodes beyond. The old
/// implementation was capped at the 4 inline entries and returned a
/// bogus ENOSPC for the 5th fragment.
fn add_block_to_inode_extent(
    fs: &Ext4FileSystem,
    ino: u32,
    inode: &mut Ext4InodeOnDisk,
    block_nr: u64,
    block_size: u32,
) -> Result<(), i32> {
    // Calculate which logical block this new block will be
    let current_blocks = inode.i_size / block_size;
    let logical_block = current_blocks;

    let ext = crate::fs::ext4::extent::RawExtent {
        ee_block: logical_block as u32,
        phys: block_nr,
        len: 1,
        unwritten: false,
    };
    let mut meta_sectors: u64 = 0;
    let csum_seed =
        crate::fs::ext4::csum::dir_csum_seed(fs.csum_seed, ino, inode.i_generation);
    crate::fs::ext4::extent::ext4_ext_append(fs, &mut inode.i_block, &ext, &mut meta_sectors, csum_seed)?;

    inode.i_size += block_size;
    inode.i_blocks += (block_size / 512) as u32 + meta_sectors as u32;

    super::inode::write_inode_disk(fs, ino, inode)?;
    Ok(())
}

// ============================================================================
// mkdir implementation
// ============================================================================

/// Create a new directory
///
/// # Arguments
/// * `fs` - Filesystem
/// * `dir_ino` - Parent directory inode number
/// * `name` - New directory name
/// * `mode` - Mode for new directory
///
/// # Returns
/// * Ok(new_inode_number) on success
/// * Err(i32) on failure
pub fn ext4_mkdir(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    mode: u16,
) -> Result<u32, i32> {
    // Route-1 (F4 no-journal lazy write path): the journal bracket runs
    // unconditionally — on a journal-less fs ext4_journal_start returns a
    // null-journal handle whose only role is to defer this operation's
    // inline metadata syncs into the ordered publication queue (see the
    // comment in ext4/journal.rs). The worker below is unchanged.
    ext4_mkdir_inner(fs, dir_ino, name, mode)
}

fn ext4_mkdir_no_journal(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    mode: u16,
) -> Result<u32, i32> {
    // Check name length (NAME_MAX; Linux returns ENAMETOOLONG — review 5.5:
    // name_len u8 截断无检查, the u8 field would silently truncate)
    if name.is_empty() {
    return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    if name.len() > 255 {
    return Err(-(crate::errno::constants::ENAMETOOLONG as i32));
    }

    // Check if parent link count would overflow
    let parent_inode = super::inode::read_inode(fs, dir_ino)?;
    if parent_inode.i_links_count >= EXT4_LINK_MAX {
    return Err(errno::Errno::TooManyLinks.as_neg_i32());
    }

    // Allocate new inode
    let dir_mode = mode & !S_IFMT | S_IFDIR;
    let (new_ino, mut new_inode) = ext4_new_inode(fs, dir_ino, dir_mode, name)?;

    // Allocate block for directory entries
    let allocator = BlockAllocator::new(fs);
    let goal_group = (dir_ino / fs.inodes_per_group).min(fs.group_count - 1);
    let block_nr = allocator.alloc_block(goal_group)?;

    // Initialize directory with "." and ".."
    let block_size = fs.block_size as usize;
    let mut block_data = alloc::vec![0u8; block_size];

    // Create "." entry at offset 0: rec_len=12, name=".\0\0"
    let dot_entry = create_dot_entry(new_ino, 12u16);
    block_data[0..8].copy_from_slice(&dot_entry);
    block_data[8..11].copy_from_slice(b".\0\0");

    // Create ".." entry at offset 12: rec_len=block_size-12, name="..\0"
    let dotdot_offset = 12usize;
    let dotdot_rec_len = (block_size - dotdot_offset) as u16;
    let dotdot_entry = create_dotdot_entry(dir_ino, dotdot_rec_len);
    block_data[dotdot_offset..dotdot_offset + 8].copy_from_slice(&dotdot_entry);
    block_data[dotdot_offset + 8..dotdot_offset + 11].copy_from_slice(b"..\0");

    // metadata_csum: finalize the fresh dir block's checksum tail.
    dir_block_seal(fs, new_ino, &mut block_data);

    // Write directory block
    {
    write_block_from_vec(fs.device, block_nr, &block_data)?;
    }

    // Update new inode's block mapping. New inodes are EXTENT-based (see
    // ext4_new_inode): the first block must become a WRITTEN extent entry
    // in i_block — the old `i_block[0] = block_nr` indirect-style store
    // overwrote the extent HEADER with the block number, corrupting the
    // tree before the directory was ever read.
    if (new_inode.i_flags & 0x80000) != 0 {
    use super::extent::EXT4_EXT_MAGIC;
    // INV-EXT4-IBLOCK-HDR: i_block is 60 bytes — a 12-byte header plus
    // one 12-byte extent entry fits with room to spare (the accessor
    // bounds-checks both views).
    {
        let hdr = super::extent::iblock_header_mut(&mut new_inode.i_block);
        hdr.eh_magic = EXT4_EXT_MAGIC;
        hdr.eh_entries = 1;
        hdr.eh_max = 4;
        hdr.eh_depth = 0;
        hdr.eh_generation = 0;
    }
    {
        let e = super::extent::iblock_extent_mut(&mut new_inode.i_block, 0)
            .expect("header + first extent entry fit in i_block");
        e.ee_block = 0;
        e.ee_len = 1; // written
        e.ee_start_hi = (block_nr >> 32) as u16;
        e.ee_start_lo = block_nr as u32;
    }
    } else {
    new_inode.i_block[0] = block_nr as u32;
    }
    new_inode.i_size = block_size as u32;
    new_inode.i_blocks = (block_size / 512) as u32;
    new_inode.i_links_count = 2; // "." and parent's entry

    // Write new inode
    super::inode::write_inode_disk(fs, new_ino, &new_inode)?;

    // Add entry to parent directory
    ext4_add_entry_locked(fs, dir_ino, name, new_ino, file_type::EXT4_FT_DIR)?;

    // a2: the new directory is now REFERENCED — count it in its group
    // (after add_entry so a failed publish does not over-count).
    update_group_desc_used_dirs(fs, (new_ino - 1) / fs.inodes_per_group, 1);

    // Update parent link count. RE-READ the parent: ext4_add_entry above may
    // have grown the directory (new block, i_size/i_block updates written
    // via write_inode_disk inside add_block_to_inode). Writing the snapshot
    // taken at function entry rolled those updates back and silently
    // unlinked the new entry from the inode (EXT4-H7 class; rename got this
    // fix, mkdir had not).
    let mut parent = super::inode::read_inode(fs, dir_ino)?;
    parent.i_links_count += 1;
    let sec = crate::drivers::rtc::wall_secs() as u32;
    parent.i_mtime = sec;
    parent.i_ctime = sec;
    super::inode::write_inode_disk(fs, dir_ino, &parent)?;

    // Per-op publication of THIS mkdir's deferred entry record is GONE
    // (perf, the e3c1ec35/fab0e029 saga resolved by batching): the scoped
    // drain here cost 5-8 synchronous block round trips at EVERY mkdir
    // return — p6_mkdrmdir 15.5-30ms vs the reference kernel's ~150us
    // (pa85: journal/no-journal arms flat, the drain owned the cost; the
    // drain's only product was durability POSIX does not promise — entry
    // durability belongs to fsync(dirfd)). Ordering is NOT lost: the
    // records stay queued with their H1/H2 guards enforced at every
    // out-of-band write (sync_dirty_buffer, eviction Phase 4, journal
    // write-through), and the queue is kept short by the op-boundary
    // batch drain (bio::publication_batch_drain, PUB_BATCH=64) that
    // every entry op pays amortized instead of per-op — the fab0e029
    // lesson: deleting this drain WITHOUT the batch bound pushed the
    // deferred bill onto the next constrained writer (unlink 100x).
    // Durability points remain fsync/sync(2)/eviction/commit.
    crate::debug::fsw::note_pub_lazy();

    Ok(new_ino)
}

fn ext4_mkdir_inner(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    mode: u16,
) -> Result<u32, i32> {
    // fsw op-cost anatomy: whole-bracket duration (guard to stop), us.
    let t0 = crate::drivers::timer::monotonic_ns_since_boot();
    // Serialize entry mutations BEFORE the journal bracket (see
    // ENTRY_MUTEX): nobody sleeps on the mutex holding an open handle.
    assert_entry_runs_under_big_lock();
    let _entry_guard = ENTRY_MUTEX.guard();
    let mut handle = super::journal::ext4_journal_start(fs, 12)?;
    // SAFETY: handle is a local variable from ext4_journal_start; set_current_handle stores it in a thread-local for jbd2 metadata journaling during this operation.
    set_current_handle(&mut handle);
    // PRE-capture window: record this operation's own metadata dirtied
    // before the entry publication (see defer_entry_publication).
    handle.begin_pre_capture(crate::fs::bio::dev_key_of(fs.device));

    let result = ext4_mkdir_no_journal(fs, dir_ino, name, mode);

    // SAFETY: clear_current_handle resets the thread-local journal handle to None; no other references to handle exist after this point.
    clear_current_handle();
    super::journal::ext4_journal_stop(&mut handle)?;
    crate::debug::fsw::note_mkdir_us(
        (crate::drivers::timer::monotonic_ns_since_boot().saturating_sub(t0)) / 1000,
    );
    result
}

/// Create "." entry
fn create_dot_entry(ino: u32, rec_len: u16) -> [u8; 8] {
    let mut entry = [0u8; 8];
    entry[0..4].copy_from_slice(&ino.to_le_bytes());
    entry[4..6].copy_from_slice(&rec_len.to_le_bytes());
    entry[6] = 1; // name_len = 1
    entry[7] = file_type::EXT4_FT_DIR;
    entry
}

/// Create ".." entry
fn create_dotdot_entry(ino: u32, rec_len: u16) -> [u8; 8] {
    let mut entry = [0u8; 8];
    entry[0..4].copy_from_slice(&ino.to_le_bytes());
    entry[4..6].copy_from_slice(&rec_len.to_le_bytes());
    entry[6] = 2; // name_len = 2
    entry[7] = file_type::EXT4_FT_DIR;
    entry
}

// ============================================================================
// create implementation
// ============================================================================

/// Create a new regular file
///
/// # Arguments
/// * `fs` - Filesystem
/// * `dir_ino` - Parent directory inode number
/// * `name` - New file name
/// * `mode` - Mode for new file
///
/// # Returns
/// * Ok(new_inode_number) on success
/// * Err(i32) on failure
pub fn ext4_create(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    mode: u16,
) -> Result<u32, i32> {
    // Route-1 (F4 no-journal lazy write path): the bracket runs
    // unconditionally — a journal-less fs gets a null-journal handle
    // that only defers this operation's metadata syncs into the
    // ordered publication queue (see ext4/journal.rs).
    // Serialize entry mutations BEFORE the journal bracket (see
    // ENTRY_MUTEX): nobody sleeps on the mutex holding an open handle.
    assert_entry_runs_under_big_lock();
    let _entry_guard = ENTRY_MUTEX.guard();
    let mut handle = super::journal::ext4_journal_start(fs, 8)?;
    // SAFETY: handle is a local variable from ext4_journal_start; set_current_handle stores it in a thread-local for jbd2 metadata journaling during this operation.
    set_current_handle(&mut handle);
    // PRE-capture window (see defer_entry_publication).
    handle.begin_pre_capture(crate::fs::bio::dev_key_of(fs.device));
    let t0 = if crate::trace::EVENT_OPENPATH.armed() {
        crate::drivers::timer::read_time()
    } else {
        0
    };
    let result = ext4_create_inner(fs, dir_ino, name, mode, t0);
    // SAFETY: clear_current_handle resets the thread-local journal handle to None; no other references to handle exist after this point.
    clear_current_handle();
    super::journal::ext4_journal_stop(&mut handle)?;
    result
}

fn ext4_create_inner(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    mode: u16,
    t0: u64,
) -> Result<u32, i32> {
    // Check name length (NAME_MAX; Linux returns ENAMETOOLONG — review 5.5:
    // name_len u8 截断无检查, the u8 field would silently truncate)
    if name.is_empty() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    if name.len() > 255 {
        return Err(-(crate::errno::constants::ENAMETOOLONG as i32));
    }

    // Allocate new inode
    let file_mode = mode & !S_IFMT | S_IFREG;
    let (new_ino, new_inode) = ext4_new_inode(fs, dir_ino, file_mode, name)?;

    // Write new inode (empty file)
    super::inode::write_inode_disk(fs, new_ino, &new_inode)?;
    let armed = crate::trace::EVENT_OPENPATH.armed();
    if armed {
        crate::trace::trace_openpath(
            7,
            1,
            (crate::drivers::timer::read_time().saturating_sub(t0)) / 10,
        );
    }

    // Add entry to parent directory
    ext4_add_entry_locked(fs, dir_ino, name, new_ino, file_type::EXT4_FT_REG_FILE)?;
    if armed {
        crate::trace::trace_openpath(
            8,
            1,
            (crate::drivers::timer::read_time().saturating_sub(t0)) / 10,
        );
    }

    // Parent directory timestamps (review 5.5)
    touch_parent_dir(fs, dir_ino);

    Ok(new_ino)
}

// ============================================================================
// mknod implementation (device nodes / FIFOs on ext4)
// ============================================================================

/// Linux new_encode_dev() (include/linux/kdev_t.h): the on-disk encoding
/// ext4 uses for i_rdev in i_block[0] of character/block device inodes.
fn new_encode_dev(dev: u64) -> u32 {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & !0xff);
    ((minor & 0xff) | ((major & 0xfff) << 8) | ((minor & !0xff) << 12)) as u32
}

/// Create a special inode (FIFO / char / block device) — LTP fgetxattr02
/// and the mknod family mknod(2) device nodes on the ext4 rootfs; the old
/// EPERM fallback (device mknod outside /dev) TBROK'd their setups.
pub fn ext4_mknod(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    mode: u16,
    dev: u64,
) -> Result<u32, i32> {
    // Route-1 (F4 no-journal lazy write path): the bracket runs
    // unconditionally — a journal-less fs gets a null-journal handle
    // that only defers this operation's metadata syncs into the
    // ordered publication queue (see ext4/journal.rs).
    // Serialize entry mutations BEFORE the journal bracket (see
    // ENTRY_MUTEX): nobody sleeps on the mutex holding an open handle.
    assert_entry_runs_under_big_lock();
    let _entry_guard = ENTRY_MUTEX.guard();
    let mut handle = super::journal::ext4_journal_start(fs, 8)?;
    // SAFETY: handle is a local variable from ext4_journal_start; set_current_handle stores it in a thread-local for jbd2 metadata journaling during this operation.
    set_current_handle(&mut handle);
    handle.begin_pre_capture(crate::fs::bio::dev_key_of(fs.device));
    let result = ext4_mknod_inner(fs, dir_ino, name, mode, dev);
    // SAFETY: clear_current_handle resets the thread-local journal handle to None; no other references to handle exist after this point.
    clear_current_handle();
    super::journal::ext4_journal_stop(&mut handle)?;
    result
}

fn ext4_mknod_inner(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    mode: u16,
    dev: u64,
) -> Result<u32, i32> {
    if name.is_empty() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    if name.len() > 255 {
        return Err(-(crate::errno::constants::ENAMETOOLONG as i32));
    }

    let file_mode = mode;
    let (new_ino, mut new_inode) = ext4_new_inode(fs, dir_ino, file_mode, name)?;

    // Device nodes: rdev lives in i_block[0] (ext4_iget's
    // new_decode_dev(le32_to_cpu(raw_inode->i_block[0]))).
    if file_mode & 0o170000 == 0o020000 || file_mode & 0o170000 == 0o060000 {
        new_inode.i_block[0] = new_encode_dev(dev);
    }

    // Write new inode
    super::inode::write_inode_disk(fs, new_ino, &new_inode)?;

    // Add directory entry with the device file type
    let ft = file_type_from_mode(file_mode);
    ext4_add_entry_locked(fs, dir_ino, name, new_ino, ft)?;

    touch_parent_dir(fs, dir_ino);

    Ok(new_ino)
}

// ============================================================================
// symlink implementation
// ============================================================================

/// Create a symbolic link
///
/// # Arguments
/// * `fs` - Filesystem
/// * `dir_ino` - Parent directory inode number
/// * `name` - Link name
/// * `target` - Symlink target path
///
/// # Returns
/// * Ok(inode number) on success
/// * Err(i32) on failure
pub fn ext4_symlink(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    target: &[u8],
) -> Result<u32, i32> {
    // Route-1 (F4 no-journal lazy write path): the bracket runs
    // unconditionally — a journal-less fs gets a null-journal handle
    // that only defers this operation's metadata syncs into the
    // ordered publication queue (see ext4/journal.rs).
    // Serialize entry mutations BEFORE the journal bracket (see
    // ENTRY_MUTEX): nobody sleeps on the mutex holding an open handle.
    assert_entry_runs_under_big_lock();
    let _entry_guard = ENTRY_MUTEX.guard();
    let mut handle = super::journal::ext4_journal_start(fs, 8)?;
    // SAFETY: handle is a local variable from ext4_journal_start; set_current_handle stores it in a thread-local for jbd2 metadata journaling during this operation.
    set_current_handle(&mut handle);
    // PRE-capture window (see defer_entry_publication).
    handle.begin_pre_capture(crate::fs::bio::dev_key_of(fs.device));
    let result = ext4_symlink_inner(fs, dir_ino, name, target);
    // SAFETY: clear_current_handle resets the thread-local journal handle to None; no other references to handle exist after this point.
    clear_current_handle();
    super::journal::ext4_journal_stop(&mut handle)?;
    result
}

fn ext4_symlink_inner(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
    target: &[u8],
) -> Result<u32, i32> {
    // Check name length (NAME_MAX; Linux returns ENAMETOOLONG — review 5.5:
    // name_len u8 截断无检查, the u8 field would silently truncate)
    if name.is_empty() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    if name.len() > 255 {
        return Err(-(crate::errno::constants::ENAMETOOLONG as i32));
    }

    // Allocate new inode with S_IFLNK mode
    let (new_ino, mut new_inode) = ext4_new_inode(fs, dir_ino, S_IFLNK | 0o777, name)?;

    if target.len() <= 60 {
        // Fast symlink: target stored inline in i_block array (60 bytes = 15 * 4)
        // src and dst are the local inode's inline block array; sizes
        // derive from the ext4 inode layout (target.len() <= 60).
        crate::fs::edges::kcopy(
            new_inode.i_block.as_mut_ptr() as *mut u8,
            0,
            target.as_ptr(),
            0,
            target.len(),
        );
        new_inode.i_size = target.len() as u32;
    } else {
        // Slow symlink: target stored in data block
        let mut allocator = BlockAllocator::new(fs);
        let goal_group = (dir_ino / fs.inodes_per_group).min(fs.group_count - 1);
        let blocknr = allocator.alloc_block(goal_group)? as u32;

        // Write target path to data block
        let mut block_data = alloc::vec![0u8; fs.block_size as usize];
        block_data[..target.len()].copy_from_slice(target);
        { write_block_from_vec(fs.device, blocknr as u64, &block_data)?; }

        new_inode.i_block[0] = blocknr;
        new_inode.i_size = target.len() as u32;
        // i_blocks counts 512-byte sectors
        new_inode.i_blocks += (fs.block_size as u32) / 512;
    }

    // Write inode to disk
    super::inode::write_inode_disk(fs, new_ino, &new_inode)?;

    // Add directory entry
    ext4_add_entry_locked(fs, dir_ino, name, new_ino, file_type::EXT4_FT_SYMLINK)?;

    // Parent directory timestamps (review 5.5)
    touch_parent_dir(fs, dir_ino);

    Ok(new_ino)
}

// ============================================================================
// link implementation
// ============================================================================

/// Create a hard link
///
/// # Arguments
/// * `fs` - Filesystem
/// * `dir_ino` - Parent directory inode number
/// * `target_ino` - Target inode number to link to
/// * `name` - New link name
///
/// # Returns
/// * Ok(()) on success
/// * Err(i32) on failure
pub fn ext4_link(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    target_ino: u32,
    name: &[u8],
) -> Result<(), i32> {
    // Route-1 (F4 no-journal lazy write path): the bracket runs
    // unconditionally — a journal-less fs gets a null-journal handle
    // that only defers this operation's metadata syncs into the
    // ordered publication queue (see ext4/journal.rs).
    // Serialize entry mutations BEFORE the journal bracket (see
    // ENTRY_MUTEX): nobody sleeps on the mutex holding an open handle.
    assert_entry_runs_under_big_lock();
    let _entry_guard = ENTRY_MUTEX.guard();
    let mut handle = super::journal::ext4_journal_start(fs, 6)?;
    // SAFETY: handle is a local variable from ext4_journal_start; set_current_handle stores it in a thread-local for jbd2 metadata journaling during this operation.
    set_current_handle(&mut handle);
    // PRE-capture window (see defer_entry_publication).
    handle.begin_pre_capture(crate::fs::bio::dev_key_of(fs.device));
    let result = ext4_link_inner(fs, dir_ino, target_ino, name);
    // SAFETY: clear_current_handle resets the thread-local journal handle to None; no other references to handle exist after this point.
    clear_current_handle();
    super::journal::ext4_journal_stop(&mut handle)?;
    result
}

fn ext4_link_inner(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    target_ino: u32,
    name: &[u8],
) -> Result<(), i32> {
    // Validate name (NAME_MAX; ENAMETOOLONG per Linux)
    if name.is_empty() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    if name.len() > 255 {
        return Err(-(crate::errno::constants::ENAMETOOLONG as i32));
    }

    // Read target inode
    let mut target_inode = super::inode::read_inode(fs, target_ino)?;

    // Cannot hard link to directories
    if (target_inode.i_mode & S_IFMT) == S_IFDIR {
        return Err(errno::Errno::IsADirectory.as_neg_i32());
    }

    // Check link count limit
    if target_inode.i_links_count >= EXT4_LINK_MAX {
        return Err(errno::Errno::TooManyLinks.as_neg_i32());
    }

    // Check if name already exists in parent directory
    let dir_inode = super::inode::read_inode(fs, dir_ino)?;
    if find_dir_entry(fs, &dir_inode, name).is_ok() {
        return Err(errno::Errno::FileExists.as_neg_i32());
    }

    // Increment link count
    target_inode.i_links_count += 1;

    // Update timestamp
    let sec = crate::drivers::rtc::wall_secs() as u32;
    target_inode.i_ctime = sec;

    // Write updated inode back
    super::inode::write_inode_disk(fs, target_ino, &target_inode)?;

    // Add directory entry with the TARGET's real file type — a hard link
    // to a symlink/device used to be recorded as a regular file
    // (review 5.5 sibling: rename 保留原 file_type).
    ext4_add_entry_locked(fs, dir_ino, name, target_ino, file_type_from_mode(target_inode.i_mode))?;

    // Parent directory timestamps (review 5.5: 父目录时间戳更新补全)
    touch_parent_dir(fs, dir_ino);

    Ok(())
}

/// Reap a deferred-deleted inode: dtime-mark it, free its data blocks and
/// its inode number (called from ext4_destroy_inode / the pending queue).
///
/// Idempotent via the on-disk marker: an inode with dtime != 0 was already
/// reaped and is skipped, so duplicate VFS objects for one disk inode (an
/// icache eviction can leave two) cannot double-free.
///
/// R20-FS1 (5b88fd42 follow-up, perf-lane conviction): the three writes
/// run inside a journal transaction. The eager path executed this exact
/// trio inside the unlink transaction, so its writes deferred under the
/// handle and batched at commit; the deferred reap originally ran them
/// OUTSIDE any handle — each became an out-of-band synchronous virtio
/// round trip firing publication_constrained against accumulated
/// delete-side records (constraint-flush storms: fsw pc 40 -> 3997,
/// p6_unlink 11.7ms vs the 89-152us class). The bracket restores the
/// eager batching, and also restores jbd2 revokes for the freed blocks
/// (revoke_freed_block is a no-op without a current handle — the
/// unbracketed reap silently skipped them on journalled fs).
/// Ordering: R20-FS1's inode-first order is buffer order inside the one
/// transaction, so it survives the deferral; the caller (flush_pending_
/// reaps) holds EXT4_BIG_LOCK, the same nesting every entry wrapper's
/// journal bracket runs under.
pub(crate) fn ext4_reap_unlinked(
    fs: &Ext4FileSystem,
    ino: u32,
) -> Result<(), i32> {
    let mut inode = super::inode::read_inode(fs, ino)?;
    if inode.i_links_count != 0 || inode.i_dtime != 0 {
        // Still linked, or already reaped — nothing to do. Checked BEFORE
        // the bracket: a no-op reap must not open a transaction.
        return Ok(());
    }
    let mut handle = super::journal::ext4_journal_start(fs, 12)?;
    // SAFETY: handle is a local variable from ext4_journal_start;
    // set_current_handle stores it in a thread-local for jbd2 metadata
    // journaling during this operation; clear_current_handle below resets
    // it before the stack slot dies.
    set_current_handle(&mut handle);
    let result = (|| -> Result<(), i32> {
        // R20-FS1 order (same as the old eager path): persist the dead
        // inode FIRST (dtime set), then free blocks, then the inode number.
        inode.i_dtime = 1;
        super::inode::write_inode_disk(fs, ino, &inode)?;
        free_inode_blocks(fs, ino, &inode)?;
        // R107: erase the stale map (see erase_dead_inode_map) so no
        // later reader of this dead inode can re-free the blocks.
        erase_dead_inode_map(fs, ino, &mut inode)?;
        let was_dir = inode.is_dir();
        free_inode(fs, ino)?;
        if was_dir {
            // a2: a referenced directory left this group (deferred-delete
            // path — the unlink that dropped its last link happened while
            // the dirent was already gone, so it was counted).
            update_group_desc_used_dirs(fs, (ino - 1) / fs.inodes_per_group, -1);
        }
        Ok(())
    })();
    // SAFETY: clear_current_handle resets the thread-local journal handle
    // to None; no other references to handle exist after this point.
    clear_current_handle();
    super::journal::ext4_journal_stop(&mut handle)?;
    result
}

// ============================================================================
// unlink implementation
// ============================================================================

/// Delete a directory entry
///
/// # Arguments
/// * `fs` - Filesystem
/// * `dir_ino` - Parent directory inode number
/// * `name` - Entry name to delete
///
/// # Returns
/// * Ok(deleted_inode_number) on success
/// * Err(i32) on failure
pub fn ext4_delete_entry(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
) -> Result<u32, i32> {
    // Serialize against every other entry mutation (see ENTRY_MUTEX).
    let _entry_guard = ENTRY_MUTEX.guard();
    ext4_delete_entry_locked(fs, dir_ino, name)
}

/// Unlocked body of ext4_delete_entry — caller holds ENTRY_MUTEX.
fn ext4_delete_entry_locked(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
) -> Result<u32, i32> {
    // Dir-blocks memo soundness (23rd): see the twin in
    // ext4_add_entry_locked.
    fs.dir_blocks_purge(dir_ino);
    // Read parent directory inode
    let dir_inode = super::inode::read_inode(fs, dir_ino)?;

    // htree-indexed directory: locate the entry through the dx tree
    // (reference ext4_delete_entry — the leaf the probe returns is a
    // normal dirent block, so the merge-edit below is shared). The index
    // itself needs no bookkeeping on delete: leaves keep their empty
    // slots and the reference never merges index nodes.
    let located = if dir_inode.i_flags & super::features::EXT4_INDEX_FL != 0 {
        match super::htree_write::dx_locate(fs, &dir_inode, name) {
            Some(Ok(loc)) => Some(loc),
            Some(Err(super::htree_write::ERR_BAD_DX_DIR)) => None,
            Some(Err(e)) => return Err(e),
            None => None,
        }
    } else {
        None
    };
    let found = match located {
        Some(loc) => loc,
        None => find_dir_entry(fs, &dir_inode, name)?,
    };
    let (block_nr, offset, entry_ino) = found;

    // Read the block
    let block_size = fs.block_size as usize;
    let mut block_data = {
        read_block_to_vec(fs.device, block_nr, block_size)?
    };

    // Get current entry's record length
    let rec_len = u16::from_le_bytes([block_data[offset + 4], block_data[offset + 5]]);

    // Find previous entry
    let prev_offset = find_prev_entry(&block_data, offset, block_size);

    if prev_offset != offset {
        // Merge with previous entry
        let prev_rec_len = u16::from_le_bytes([
            block_data[prev_offset + 4],
            block_data[prev_offset + 5],
        ]);

        let new_rec_len = prev_rec_len + rec_len;
        let new_rec_bytes = new_rec_len.to_le_bytes();
        block_data[prev_offset + 4] = new_rec_bytes[0];
        block_data[prev_offset + 5] = new_rec_bytes[1];
    }

    // Clear the entry (set inode to 0)
    block_data[offset..offset + 4].copy_from_slice(&0u32.to_le_bytes());

    // metadata_csum: finalize the dir block's checksum tail.
    dir_block_seal(fs, dir_ino, &mut block_data);

    // Write block back
    {
        write_block_from_vec(fs.device, block_nr, &block_data)?;
    }

    Ok(entry_ino)
}

/// Find directory entry
fn find_dir_entry(
    fs: &Ext4FileSystem,
    dir_inode: &Ext4InodeOnDisk,
    name: &[u8],
) -> Result<(u64, usize, u32), i32> {
    let block_size = fs.block_size as usize;
    let dir_size = dir_inode.i_size as usize;
    let num_blocks = if block_size > 0 {
        (dir_size + block_size - 1) / block_size
    } else {
        0
    };

    // Bidirectional block walk (perf, same anatomy as the add-entry
    // tail-first fix): a linear-from-0 search pays the FULL directory
    // walk for every entry that lives near the tail — under churn
    // (create/delete loops, rename targets) recently created entries are
    // appended at the tail, and every rmdir/unlink/rename of them walked
    // all ~63 blocks of the pbench tree. Names are unique within a
    // directory (creators check existence first), so the search order
    // only decides SPEED, not the result: alternating from both ends
    // finds tail-resident and head-resident entries in 1-2 blocks and
    // halves the worst case (middle of the directory).
    let n = num_blocks as u64;
    let mut lo = 0u64;
    let mut hi = n; // exclusive
    let mut from_tail = true;
    while lo < hi {
        let block_idx = if from_tail { hi - 1 } else { lo };
        if from_tail {
            hi -= 1;
        } else {
            lo += 1;
        }
        from_tail = !from_tail;

        let block_nr = get_dir_block_nr(fs, dir_inode, block_idx)?;

        if block_nr == 0 {
            continue;
        }

        // In-place scan of the cached buffer (perf: the old
        // read_block_to_vec cloned 4 KiB per block per lookup — a
        // kernel-heap alloc+copy for every block of every lookup into a
        // large directory).
        // SAFETY: bread returns a valid BufferHead pointer; b_data is a
        // block_size-byte Vec; brelse releases the cache reference after
        // the scan (the hit path copies nothing — it returns positions).
        let scan = {
            let bh = match bio::bread(fs.device, block_nr) {
                Some(b) => b,
                None => return Err(errno::Errno::IOError.as_neg_i32()),
            };
            let r = scan_dir_block_for_name(bio::bh_data(&bh), name, block_size);
            bio::brelse(bh);
            r
        };
        if let Some((offset, ino)) = scan {
            return Ok((block_nr, offset, ino));
        }
    }

    Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())
}

/// Update a directory's mtime/ctime (wall-clock epoch seconds — see the
/// ext4_setattr timestamp note).
fn touch_parent_dir(fs: &Ext4FileSystem, dir_ino: u32) {
    // In-place time stamp (reference add_dirent_to_buf: the dir's
    // mtime/ctime are set in the VFS in-memory inode and persisted by
    // mark_inode_dirty — no synchronous disk round trip on the create
    // path). The old shape was read_inode (bread + 4 K clone) +
    // write_inode_disk (bread + in-place memcpy + dirty): two page-cache
    // round trips + two 4 K clones per create for a two-word stamp.
    // Same math as write_inode_disk; the dirty state carries through
    // with_block_mut's deferred edge (journal handle active → deferred
    // sync, matching the rest of the entry path).
    if dir_ino == 0 || dir_ino > fs.total_inodes || fs.inodes_per_group == 0
        || fs.inode_size == 0 || fs.inode_size as u32 > fs.block_size
    {
        return;
    }
    let group = (dir_ino - 1) / fs.inodes_per_group;
    let index = (dir_ino - 1) % fs.inodes_per_group;
    let inode_table_start = {
        let group_descs = fs.group_descs.lock();
        if group as usize >= group_descs.len() {
            return;
        }
        let gd = &group_descs[group as usize];
        (gd.bg_inode_table_lo as u64) | ((gd.bg_inode_table_hi as u64) << 32)
    };
    let inodes_per_block = fs.block_size / (fs.inode_size as u32);
    let block_offset = index / inodes_per_block;
    let in_block_offset = ((index % inodes_per_block) * (fs.inode_size as u32)) as usize;
    let sec = crate::drivers::rtc::wall_secs() as u32;
    let (inode_size, csum_seed) = (fs.inode_size as usize, fs.csum_seed);
    let metadata_csum = fs.metadata_csum;
    bio::with_block_mut(fs.device, inode_table_start + block_offset as u64, |data, _| -> Result<(), i32> {
        stamp_dir_inode_times(
            data,
            in_block_offset,
            inode_size,
            dir_ino,
            sec,
            metadata_csum,
            csum_seed,
        );
        Ok(())
    })
    .ok();
}

/// Stamp a directory inode's ctime and mtime in its inode-table block and
/// re-seal the slot. `block` is the whole inode-table block,
/// `in_block_offset` the slot's offset in it, `inode_size` s_inode_size.
///
/// The field offsets come from the on-disk struct: i_ctime at 12,
/// i_mtime at 16 (i_dtime follows at 20). The seal covers the FULL slot
/// under the filesystem seed — reference ext4_inode_csum_set, whose
/// per-inode seed crc32c(crc32c(s_csum_seed, ino), generation) is what
/// `inode_csum_set` folds in itself. The old shape wrote the stamp into
/// i_mtime and i_dtime, and sealed only the 172-byte struct prefix under
/// a seed that hashed the inode number twice: on a metadata_csum
/// filesystem every create in a directory left the directory's inode
/// failing read_inode's checksum, so each later unlink, rmdir or mkdir
/// in it returned EIO.
pub(crate) fn stamp_dir_inode_times(
    block: &mut [u8],
    in_block_offset: usize,
    inode_size: usize,
    dir_ino: u32,
    sec: u32,
    metadata_csum: bool,
    csum_seed: u32,
) {
    const CTIME_OFF: usize = core::mem::offset_of!(super::inode::Ext4InodeOnDisk, i_ctime);
    const MTIME_OFF: usize = core::mem::offset_of!(super::inode::Ext4InodeOnDisk, i_mtime);
    let end = in_block_offset + inode_size;
    if inode_size == 0 || end > block.len() || MTIME_OFF + 4 > inode_size {
        return;
    }
    block[in_block_offset + CTIME_OFF..in_block_offset + CTIME_OFF + 4]
        .copy_from_slice(&sec.to_le_bytes());
    block[in_block_offset + MTIME_OFF..in_block_offset + MTIME_OFF + 4]
        .copy_from_slice(&sec.to_le_bytes());
    if metadata_csum {
        super::csum::inode_csum_set(csum_seed, dir_ino, &mut block[in_block_offset..end]);
    }
}

/// Map an inode mode to the ext4 directory-entry file type.
fn file_type_from_mode(mode: u16) -> u8 {
    match mode & S_IFMT {
        S_IFDIR => file_type::EXT4_FT_DIR,
        S_IFREG => file_type::EXT4_FT_REG_FILE,
        0o020000 => file_type::EXT4_FT_CHRDEV,
        0o060000 => file_type::EXT4_FT_BLKDEV,
        0o010000 => file_type::EXT4_FT_FIFO,
        0o140000 => file_type::EXT4_FT_SOCK,
        S_IFLNK => file_type::EXT4_FT_SYMLINK,
        _ => file_type::EXT4_FT_UNKNOWN,
    }
}

/// Walk the ".." chain starting at `dir_ino` and report whether
/// `ancestor_ino` appears (bounded walk: corrupt trees cannot loop us).
fn is_descendant_of(fs: &Ext4FileSystem, dir_ino: u32, ancestor_ino: u32) -> bool {
    let mut current = dir_ino;
    for _ in 0..64 {
        if current == ancestor_ino {
            return true;
        }
        let dir_inode = match super::inode::read_inode(fs, current) {
            Ok(i) => i,
            Err(_) => return false,
        };
        // Read the ".." entry from the first block.
        let block_nr = match get_dir_block_nr(fs, &dir_inode, 0) {
            Ok(b) if b != 0 => b,
            _ => return false,
        };
        let block_data = {
            match read_block_to_vec(fs.device, block_nr, fs.block_size as usize) {
                Ok(d) => d,
                Err(_) => return false,
            }
        };
        if block_data.len() < 24 {
            return false;
        }
        // "." at offset 0; ".." follows at dot_rec_len.
        let dot_rec_len =
            u16::from_le_bytes([block_data[4], block_data[5]]) as usize;
        if dot_rec_len < 12 || dot_rec_len + 12 > block_data.len() {
            return false;
        }
        let parent = u32::from_le_bytes([
            block_data[dot_rec_len],
            block_data[dot_rec_len + 1],
            block_data[dot_rec_len + 2],
            block_data[dot_rec_len + 3],
        ]);
        if parent == 0 || parent == current {
            return false; // filesystem root
        }
        current = parent;
    }
    false
}

/// Find previous entry in directory block
fn find_prev_entry(block_data: &[u8], target_offset: usize, block_size: usize) -> usize {
    let mut offset = 0;

    while offset + 8 <= block_size {
        let rec_len = u16::from_le_bytes([
            block_data[offset + 4],
            block_data[offset + 5],
        ]) as usize;

        if rec_len == 0 {
            break;
        }

        if offset + rec_len == target_offset {
            return offset;
        }

        offset += rec_len;
    }

    target_offset // No previous entry found
}

/// Unlink a file
///
/// # Arguments
/// * `fs` - Filesystem
/// * `dir_ino` - Parent directory inode number
/// * `name` - Entry name to unlink
///
/// # Returns
/// * Ok(()) on success
/// * Err(i32) on failure
pub fn ext4_unlink(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
) -> Result<(), i32> {
    // Route-1 (F4 no-journal lazy write path): the bracket runs
    // unconditionally — a journal-less fs gets a null-journal handle
    // that only defers this operation's metadata syncs into the
    // ordered publication queue (see ext4/journal.rs).
    // Serialize entry mutations BEFORE the journal bracket (see
    // ENTRY_MUTEX): nobody sleeps on the mutex holding an open handle.
    assert_entry_runs_under_big_lock();
    let _entry_guard = ENTRY_MUTEX.guard();
    // fsw op-cost anatomy: whole-bracket duration (us).
    let t0 = crate::drivers::timer::monotonic_ns_since_boot();
    let mut handle = super::journal::ext4_journal_start(fs, 8)?;
    // SAFETY: handle is a local variable from ext4_journal_start; set_current_handle stores it in a thread-local for jbd2 metadata journaling during this operation.
    set_current_handle(&mut handle);
    let result = ext4_unlink_inner(fs, dir_ino, name);
    // SAFETY: clear_current_handle resets the thread-local journal handle to None; no other references to handle exist after this point.
    clear_current_handle();
    super::journal::ext4_journal_stop(&mut handle)?;
    crate::debug::fsw::note_unlink_us(
        (crate::drivers::timer::monotonic_ns_since_boot().saturating_sub(t0)) / 1000,
    );
    result
}

fn ext4_unlink_inner(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
) -> Result<(), i32> {
    // Check name (NAME_MAX; ENAMETOOLONG per Linux)
    if name.is_empty() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    if name.len() > 255 {
        return Err(-(crate::errno::constants::ENAMETOOLONG as i32));
    }

    // unlink(2) on a directory must fail EISDIR BEFORE the directory entry
    // is removed (review 5.5: unlink 目录无 EISDIR — the old code tore the
    // directory down and only then noticed).
    let mut dir_block_hint: Option<u64> = None;
    {
        let dir_inode = super::inode::read_inode(fs, dir_ino)?;
        let (blk, _, entry_ino) = find_dir_entry(fs, &dir_inode, name)?;
        let target = super::inode::read_inode(fs, entry_ino)?;
        if target.is_dir() {
            return Err(errno::Errno::IsADirectory.as_neg_i32());
        }
        dir_block_hint = Some(blk);
    }

    // Delete directory entry
    let entry_ino = ext4_delete_entry_locked(fs, dir_ino, name)?;

    // CRASH-SAFETY (delete side, deferred): the entry REMOVAL must be
    // persisted BEFORE any of the frees below (dead inode, data blocks,
    // inode bitmap) — a crash that lands the bitmap free first leaves a
    // stale entry naming an inode the allocator can hand out again (the
    // cross-link twin of the create-side ghost). Record the removal as a
    // publication and capture every buffer the frees dirty into its
    // `post` set; durability points drain pre -> entry -> post in order.
    // No-op without an active journal handle (nothing is deferred then,
    // so the frees' inline syncs already follow the removal's).
    let _post_capture = PostCaptureGuard::new(fs, dir_block_hint);

    // Read the unlinked inode
    let mut inode = super::inode::read_inode(fs, entry_ino)?;

    // Decrement link count
    if inode.i_links_count > 0 {
        inode.i_links_count -= 1;
    }

    // POSIX deferred deletion: when the last link goes away the inode
    // number and data blocks are NOT freed here — descriptors may still
    // hold the file (unlink-while-open, O_TMPFILE before linkat). The
    // on-disk state "links == 0 && dtime == 0" marks the pending delete;
    // ext4_destroy_inode (the last VFS inode reference dropping = last
    // close) performs the free. Freeing eagerly here let the allocator
    // hand the number to the next mkdir/create while a descriptor still
    // used the inode — the new directory cross-linked to the old file
    // (LTP open14 test03: chdir(tst03_1) ENOTDIR, stat showed the
    // tmpfile's mode).
    super::inode::write_inode_disk(fs, entry_ino, &inode)?;

    Ok(())
}

/// Delete-side publication bracket: records the directory block whose
/// entry was removed as an ordered publication and captures the buffers
/// dirtied by the subsequent frees into its `post` set. Drop disarms on
/// every exit path, so the capture window never leaks into unrelated
/// writes.
struct PostCaptureGuard {
    armed: bool,
}

impl PostCaptureGuard {
    fn new(fs: &Ext4FileSystem, dir_block: Option<u64>) -> Self {
        if let Some(blk) = dir_block {
            // get_current_handle is task-local and null-safe; the handle
            // is alive for this syscall and mutable from its owning task
            // (us) — INV-EXT4-JHANDLE-1.
            if crate::fs::edges::current_jbd2_handle().is_some() {
                let id = bio::publication_defer_entry_only(fs.device, blk);
                if let Some(h) = crate::fs::edges::current_jbd2_handle() {
                    let (mj, mi) = bio::dev_key_of(fs.device);
                    crate::fs::edges::raw_mut(h).begin_post_capture((mj, mi), id);
                }
                return PostCaptureGuard { armed: true };
            }
        }
        PostCaptureGuard { armed: false }
    }

    fn disarm(&mut self) {
        if self.armed {
            self.armed = false;
            // handle still alive (same syscall) — INV-EXT4-JHANDLE-1.
            if let Some(h) = crate::fs::edges::current_jbd2_handle() {
                crate::fs::edges::raw_mut(h).end_post_capture();
            }
        }
    }
}

impl Drop for PostCaptureGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

// ============================================================================
// rmdir implementation
// ============================================================================

/// Remove an empty directory
///
/// # Arguments
/// * `fs` - Filesystem
/// * `dir_ino` - Parent directory inode number
/// * `name` - Directory name to remove
///
/// # Returns
/// * Ok(()) on success
/// * Err(i32) on failure
pub fn ext4_rmdir(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
) -> Result<(), i32> {
    // Route-1 (F4 no-journal lazy write path): the bracket runs
    // unconditionally — a journal-less fs gets a null-journal handle
    // that only defers this operation's metadata syncs into the
    // ordered publication queue (see ext4/journal.rs).
    // Serialize entry mutations BEFORE the journal bracket (see
    // ENTRY_MUTEX): nobody sleeps on the mutex holding an open handle.
    assert_entry_runs_under_big_lock();
    let _entry_guard = ENTRY_MUTEX.guard();
    // fsw op-cost anatomy: whole-bracket duration (us).
    let t0 = crate::drivers::timer::monotonic_ns_since_boot();
    let mut handle = super::journal::ext4_journal_start(fs, 10)?;
    // SAFETY: handle is a local variable from ext4_journal_start; set_current_handle stores it in a thread-local for jbd2 metadata journaling during this operation.
    set_current_handle(&mut handle);
    let result = ext4_rmdir_inner(fs, dir_ino, name);
    // SAFETY: clear_current_handle resets the thread-local journal handle to None; no other references to handle exist after this point.
    clear_current_handle();
    super::journal::ext4_journal_stop(&mut handle)?;
    crate::debug::fsw::note_rmdir_us(
        (crate::drivers::timer::monotonic_ns_since_boot().saturating_sub(t0)) / 1000,
    );
    result
}

fn ext4_rmdir_inner(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    name: &[u8],
) -> Result<(), i32> {
    // Check name (NAME_MAX; ENAMETOOLONG per Linux)
    if name.is_empty() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    if name.len() > 255 {
        return Err(-(crate::errno::constants::ENAMETOOLONG as i32));
    }

    // fsw op-cost anatomy: per-phase nanosecond marks (FSW3 rmd1-rmd5).
    let p0 = crate::drivers::timer::monotonic_ns_since_boot();
    // Find the directory entry first
    let parent_inode = super::inode::read_inode(fs, dir_ino)?;
    let (parent_dir_block, _, target_ino) = find_dir_entry(fs, &parent_inode, name)?;

    // Read target directory inode
    let target_inode = super::inode::read_inode(fs, target_ino)?;

    // Verify it's a directory
    if (target_inode.i_mode & S_IFMT) != S_IFDIR {
        return Err(errno::Errno::NotADirectory.as_neg_i32());
    }

    // Check if directory is empty (only "." and "..")
    if !is_dir_empty(fs, &target_inode)? {
        return Err(errno::Errno::DirectoryNotEmpty.as_neg_i32());
    }
    let p1 = crate::drivers::timer::monotonic_ns_since_boot();

    // Delete directory entry from parent
    ext4_delete_entry_locked(fs, dir_ino, name)?;
    let p2 = crate::drivers::timer::monotonic_ns_since_boot();

    // CRASH-SAFETY (delete side, deferred): the entry removal must be
    // persisted BEFORE the inode/bitmap/block frees below (see
    // ext4_unlink_inner).
    let _post_capture = PostCaptureGuard::new(fs, Some(parent_dir_block));

    // Update parent link count
    let mut parent = parent_inode;
    if parent.i_links_count > 0 {
        parent.i_links_count -= 1;
    }
    super::inode::write_inode_disk(fs, dir_ino, &parent)?;

    // Free the target inode
    let mut target = target_inode;
    target.i_links_count = 0;
    target.i_dtime = 1; // TODO: get current time
    super::inode::write_inode_disk(fs, target_ino, &target)?;
    let p3 = crate::drivers::timer::monotonic_ns_since_boot();

    // Free inode in bitmap
    free_inode(fs, target_ino)?;
    // a2: a referenced directory left this group.
    update_group_desc_used_dirs(fs, (target_ino - 1) / fs.inodes_per_group, -1);
    let p4 = crate::drivers::timer::monotonic_ns_since_boot();

    // Free data blocks
    free_inode_blocks(fs, target_ino, &target)?;
    // R107: erase the stale map (see erase_dead_inode_map).
    erase_dead_inode_map(fs, target_ino, &mut target)?;
    let p5 = crate::drivers::timer::monotonic_ns_since_boot();

    crate::debug::fsw::note_rmdir_phases(
        p1.saturating_sub(p0), p2.saturating_sub(p1), p3.saturating_sub(p2),
        p4.saturating_sub(p3), p5.saturating_sub(p4),
    );

    Ok(())
}

/// Check if directory is empty
fn is_dir_empty(fs: &Ext4FileSystem, inode: &Ext4InodeOnDisk) -> Result<bool, i32> {
    let block_size = fs.block_size as usize;
    let dir_size = inode.i_size as usize;

    if dir_size == 0 {
        return Ok(true);
    }

    let num_blocks = (dir_size + block_size - 1) / block_size;

    // Counted ACROSS blocks: with the counter reset per block, a multi-
    // block directory with two live entries per block passed as "empty"
    // and rmdir deleted it (review EXT4-H5).
    let mut entry_count = 0;

    // Iterate ALL directory blocks, not just the first
    for block_idx in 0..num_blocks {
        let block_nr = get_dir_block_nr(fs, inode, block_idx as u64)?;
        if block_nr == 0 {
            continue;
        }

        let block_data = {
            read_block_to_vec(fs.device, block_nr, block_size)?
        };

        let mut offset = 0;

        while offset + 8 <= block_size {
            let rec_len = u16::from_le_bytes([
                block_data[offset + 4],
                block_data[offset + 5],
            ]);

            if rec_len == 0 {
                break;
            }

            let ino = u32::from_le_bytes([
                block_data[offset],
                block_data[offset + 1],
                block_data[offset + 2],
                block_data[offset + 3],
            ]);

            if ino == 0 {
                offset += rec_len as usize;
                continue;
            }

            entry_count += 1;

            // More than 2 entries means not empty (".", "..", and others)
            if entry_count > 2 {
                return Ok(false);
            }

            offset += rec_len as usize;
        }
    }

    Ok(true)
}

/// Free an inode in the bitmap
pub(crate) fn free_inode(fs: &Ext4FileSystem, ino: u32) -> Result<(), i32> {
    // Family a/b race closure (ext4-corrupt lane, g3 evidence): the
    // inode-bitmap read-modify-write below ran WITHOUT EXT4_BIG_LOCK —
    // the 5622f770e serialization only covered allocator.rs's mutators.
    // The reap path (flush_pending_reaps) and rmdir/rename free through
    // HERE, racing ext4_new_inode's own unlocked RMW on the same bitmap
    // block: a lost bit-clear or lost bit-set handed one inode number
    // to two owners (g3: dir inode 830 recycled under its children's
    // ".." entries — e2fsck "<830>/<1067> .. wrong file type") or
    // freed a still-referenced number (g3: dirent -> inode 2043 in the
    // bitmap's unused range). The lock is recursive per task; callers
    // already holding it (reap) re-enter harmlessly. It is taken AFTER
    // the cache invalidations below — they need no bitmap lock, and
    // holding the global lock across them lengthened the EXT4 big-lock
    // hold to the stall-report class (g4: BIGLOCK-STALL held=260).
    // Drop every cache keyed by this inode BEFORE the number can be
    // reallocated (review EXT4-H8 + icache variant):
    // - page cache: a reader that cached pages of the dying file would
    //   serve them to whatever file reuses this inode number. Plain
    //   invalidate releases every unpinned/unmapped entry here; the
    //   pinned/mapped stragglers stay as retired-but-live entries which
    //   insert's REVIVE-IN-PLACE (3c464b9ec) makes coherent again for
    //   the successor — with the pin leaks fixed (resident() probes),
    //   stragglers only remain while a mapping genuinely outlives the
    //   unlink, and the successor then shares the still-live frame
    //   instead of a dead one. (The forced-detach variant of this call
    //   was tried and withdrawn: see ORDERDEP.md — it correlated with a
    //   PT-frame double-hand storm on inode-churn-heavy boots.)
    // - VFS icache: path_lookup resurrects cached VFS Inodes, and the
    //   stale sb block map made the new file read/write through the OLD
    //   file's blocks (reproduced via `ln -s x; rm x` + file readback).
    crate::fs::page_cache::get_page_cache().invalidate_inode(fs as *const Ext4FileSystem as u64, ino as u64);
    crate::fs::inode::icache_remove(ino as u64, fs as *const Ext4FileSystem as u64);
    // Dir-blocks memo (23rd): same reuse class — a reallocated dir ino
    // must never be served the old directory's block list.
    fs.dir_blocks_purge(ino);

    let inodes_per_group = fs.inodes_per_group;
    let group = (ino - 1) / inodes_per_group;
    let ino_in_group = (ino - 1) % inodes_per_group;

    // (See the function-head note: the bitmap RMW itself runs under the
    // big lock, the cache invalidations above do not.)
    let _guard = super::EXT4_BIG_LOCK.lock();

    // Get group descriptor
    let bitmap_block = {
        let group_descs = fs.group_descs.lock();
        if group as usize >= group_descs.len() {
            return Err(errno::Errno::InvalidArgument.as_neg_i32());
        }
        group_descs[group as usize].bg_inode_bitmap_lo
    };

    // Read bitmap
    let bitmap_data = {
        read_block_to_vec(fs.device, bitmap_block as u64, fs.block_size as usize)?
    };

    // Clear bit
    let byte_idx = ino_in_group as usize / 8;
    let bit_idx = ino_in_group as usize % 8;

    let mut new_bitmap = bitmap_data.to_vec();
    new_bitmap[byte_idx] &= !(1 << bit_idx);

    // Write bitmap back
    {
        write_block_from_vec(fs.device, bitmap_block as u64, &new_bitmap)?;
    }

    // metadata_csum: refresh the inode bitmap csum (see mark_inode_used).
    if fs.metadata_csum {
        let size = (fs.inodes_per_group as usize) / 8;
        let c = super::csum::bitmap_csum(fs.csum_seed, &new_bitmap, size);
        if let Some(g) = super::allocator::group_of_bitmap(fs, bitmap_block as u64, true) {
            let _ = super::allocator::set_bitmap_csum_in_gd(fs, g, true, c);
        }
    }

    // Update group descriptor
    update_group_descriptor_inodes(fs, group, 1)?;

    // Update superblock
    update_superblock_free_inodes(fs, 1)?;

    Ok(())
}

/// ext4:ext4_free_blocks — the free funnel's event site. One record per
/// allocator free call (count = the run length; flags 0 — Rux passes no
/// EXT4_FREE_BLOCKS_* mask; mode from the dying inode). The armed check
/// is the only disabled-path cost.
#[inline]
fn trace_free_blocks(fs: &Ext4FileSystem, ino: u32, mode: u16, block: u64, count: u64) {
    if crate::trace::EVENT_EXT4_FREE_BLOCKS.armed() {
        crate::trace::trace_ext4_free_blocks(
            super::dev_id(fs),
            ino as u64,
            block,
            count,
            0,
            mode,
        );
    }
}

/// Free an indirect block and all data blocks it references (recursive for multi-level)
///
/// # Arguments
/// * `fs` - Filesystem
/// * `allocator` - Block allocator
/// * `ino` - Inode number (the ext4:ext4_free_blocks tracepoint's field)
/// * `mode` - Inode mode (same)
/// * `blocknr` - Block number of the indirect block
/// * `depth` - Indirection depth (1=single, 2=double, 3=triple)
pub(crate) fn free_indirect_block(
    fs: &Ext4FileSystem,
    allocator: &BlockAllocator,
    ino: u32,
    mode: u16,
    blocknr: u32,
    depth: u32,
) -> Result<(), i32> {
    let ptrs_per_block = (fs.block_size as usize) / 4;

    let data = {
        read_block_to_vec(fs.device, blocknr as u64, fs.block_size as usize)?
    };

    // data is block_size bytes; ptrs_per_block = block_size/4 fits exactly.
    let pointers: &[u32] = crate::fs::edges::slice_cast_at::<u32>(&data, 0, ptrs_per_block);

    for &ptr in pointers {
        if ptr == 0 { continue; }
        if depth > 1 {
            free_indirect_block(fs, allocator, ino, mode, ptr, depth - 1)?;
        } else {
            revoke_freed_block(fs, ptr as u64);
            trace_free_blocks(fs, ino, mode, ptr as u64, 1);
            allocator.free_block(ptr as u64)?;
        }
    }

    // Free the indirect block itself
    trace_free_blocks(fs, ino, mode, blocknr as u64, 1);
    allocator.free_block(blocknr as u64)?;
    Ok(())
}

/// Revoke a freed block through the CURRENT journal handle (if any).
///
/// Review 5.6 (revoke 最小实现): before a block returns to the free pool,
/// record a jbd2 revoke so recovery cannot replay an OLDER journal entry
/// for that block number over whatever file eventually reallocates it.
/// Outside a transaction (no handle) this is a no-op — the same
/// write-through property that makes our commits immediately checkpointed
/// also means an unjournaled free has no log record to suppress.
fn revoke_freed_block(fs: &Ext4FileSystem, block: u64) {
    if fs.journal.is_none() {
        return;
    }
    // reading the current task's journal handle slot is task-local;
    // the handle lives on this task's stack for the duration of the
    // enclosing ext4_* operation (set/clear bracket it).
    if let Some(handle_ptr) = crate::fs::edges::current_jbd2_handle() {
        let _ = crate::fs::edges::jbd2_revoke(handle_ptr, block, None);
    }
}

/// R107 (fi-fix-verify, P0 data-integrity): erase a dead inode's on-disk
/// block map AFTER its blocks are freed.
///
/// Every free path (deferred reap, rmdir, rename-overwrite) frees the
/// map's blocks but used to leave the map bytes in the on-disk inode. A
/// later reader of that dead inode — measured in the fv2 probe boot:
/// ftruncate() on a descriptor that survived the unlink — re-gathered
/// the STALE map and re-freed blocks that had since been REALLOCATED to
/// other files (the double-mapped-physicals corruption: two file pages,
/// one disk block, the later page's bytes overwriting the earlier's).
/// Zeroing i_block in the same generation as the free makes every later
/// gather of the inode find an empty map. One extra inode-table write
/// per file deletion.
fn erase_dead_inode_map(
    fs: &Ext4FileSystem,
    ino: u32,
    inode: &mut Ext4InodeOnDisk,
) -> Result<(), i32> {
    inode.i_block = [0; 15];
    inode.i_blocks = 0;
    super::inode::write_inode_disk(fs, ino, inode)
}

/// Free all blocks associated with an inode
pub(crate) fn free_inode_blocks(
    fs: &Ext4FileSystem,
    ino: u32,
    inode: &Ext4InodeOnDisk,
) -> Result<(), i32> {
    // The tree goes away here block by block: one tree-changing section
    // (extent::TREE_STATE).
    let _tree = crate::fs::ext4::extent::TreeWrite::new();
    let allocator = BlockAllocator::new(fs);

    // Delalloc reservations (fio-delalloc lane): the inode is going away
    // — its pending-writeback reservations are void. Free them BEFORE
    // the block frees below return space to the fs, so a reservation
    // held by a dying inode can never mask space from a live writer.
    super::file::da_release_all(fs, ino);

    // Fast symlinks store the target STRING inside i_block — there are no
    // data blocks to free. Freeing the string bytes as block numbers
    // cleared arbitrary bitmap bits (or aborted with an error, leaking the
    // inode) — review EXT4-C3.
    if inode.is_symlink() && inode.i_size <= 60 {
        return Ok(());
    }

    // R108 (fi-fix-verify, P0 crash-window data integrity): durably
    // publish an EMPTIED block map BEFORE clearing any bitmap bit. The
    // allocator's free path syncs the block bitmap synchronously
    // (write_block_bitmap), so freeing first leaves a window in which the
    // crash image carries FREE bits + a STALE on-disk map still claiming
    // them — the next boot's allocator hands those blocks to a new owner
    // and the stale map's next reader (ftruncate via a surviving fd, a
    // second reap, reuse) re-frees LIVE blocks: two file pages, one disk
    // block (the fvpop→fvset→fv1/2/3 poison chain, measured 2026-11-12).
    // Publishing the erased map first inverts the crash window into a
    // benign leak (map empty, bits still set — space loss only, never
    // aliasing). write_inode_disk syncs the inode-table block inline. The
    // gathers below keep walking the CALLER's (original, unmodified)
    // struct; the call-site erase_dead_inode_map calls become idempotent
    // re-writes of this same empty state.
    {
        let mut erased = *inode;
        erased.i_block = [0; 15];
        erased.i_blocks = 0;
        super::inode::write_inode_disk(fs, ino, &erased)?;
    }

    // Check if using extents
    if (inode.i_flags & 0x80000) != 0 {
        // Free blocks referenced by extent entries — ANY tree depth: the
        // tree engine gathers every leaf extent (external nodes included;
        // the old walker only handled the 4-entry inline root and silently
        // LEAKED every deep-tree file) and the index/leaf metadata blocks
        // are freed afterwards.
        let header = crate::fs::edges::raw_ref(
            inode.i_block.as_ptr() as *const super::extent::Ext4ExtentHeader,
        );
        if header.eh_magic == super::extent::EXT4_EXT_MAGIC {
            let exts = super::extent::ext4_ext_gather(fs, &inode.i_block)?;
            for e in &exts {
                // Run-free (one bitmap pass for the whole contiguous
                // extent): a fallocate-preallocated scratch file spans
                // 76800 blocks — per-block frees are 4 synchronous I/Os
                // each and effectively hang unlink (LTP tst_rmdir of the
                // device image timed out and leaked the space, driving
                // the whole filesystem into ENOSPC).
                revoke_freed_block(fs, e.phys);
                trace_free_blocks(fs, ino, inode.i_mode, e.phys, e.len as u64);
                allocator.free_block_run(e.phys, e.len as u64)?;
            }
            let mut freed_meta: u64 = 0;
            super::extent::ext4_ext_free_index_blocks(fs, &inode.i_block, &mut freed_meta)?;
        }
        return Ok(());
    }

    // Direct/indirect block mode: free direct blocks
    for i in 0..12 {
        if inode.i_block[i] != 0 {
            revoke_freed_block(fs, inode.i_block[i] as u64);
            trace_free_blocks(fs, ino, inode.i_mode, inode.i_block[i] as u64, 1);
            allocator.free_block(inode.i_block[i] as u64)?;
        }
    }

    // Free single indirect block
    if inode.i_block[12] != 0 {
        free_indirect_block(fs, &allocator, ino, inode.i_mode, inode.i_block[12], 1)?;
    }
    // Free double indirect block
    if inode.i_block[13] != 0 {
        free_indirect_block(fs, &allocator, ino, inode.i_mode, inode.i_block[13], 2)?;
    }
    // Free triple indirect block
    if inode.i_block[14] != 0 {
        free_indirect_block(fs, &allocator, ino, inode.i_mode, inode.i_block[14], 3)?;
    }

    Ok(())
}

// ============================================================================
// rename implementation
// ============================================================================

/// Rename a file or directory
///
/// # Arguments
/// * `fs` - Filesystem
/// * `old_dir_ino` - Old parent directory inode number
/// * `old_name` - Old entry name
/// * `new_dir_ino` - New parent directory inode number
/// * `new_name` - New entry name
///
/// # Returns
/// * Ok(()) on success
/// * Err(i32) on failure
pub fn ext4_rename(
    fs: &Ext4FileSystem,
    old_dir_ino: u32,
    old_name: &[u8],
    new_dir_ino: u32,
    new_name: &[u8],
) -> Result<(), i32> {
    // Serialize against every other entry mutation (see ENTRY_MUTEX).
    // Taken BEFORE the journal bracket: lock order is ENTRY_MUTEX ->
    // journal/buffer, and no path takes them in reverse.
    assert_entry_runs_under_big_lock();
    let _entry_guard = ENTRY_MUTEX.guard();
    // Route-1 (F4 no-journal lazy write path): the bracket runs
    // unconditionally — a journal-less fs gets a null-journal handle
    // that only defers this operation's metadata syncs into the
    // ordered publication queue (see ext4/journal.rs).
    let mut handle = super::journal::ext4_journal_start(fs, 16)?;
    // SAFETY: handle is a local variable from ext4_journal_start; set_current_handle stores it in a thread-local for jbd2 metadata journaling during this operation.
    set_current_handle(&mut handle);
    // PRE-capture window for the new-name publication (see
    // defer_entry_publication). A replace of an existing target
    // separately arms the POST window (PostCaptureGuard) after this
    // pre record has been published — the two never overlap.
    handle.begin_pre_capture(crate::fs::bio::dev_key_of(fs.device));
    let result = ext4_rename_inner(fs, old_dir_ino, old_name, new_dir_ino, new_name);
    // SAFETY: clear_current_handle resets the thread-local journal handle to None; no other references to handle exist after this point.
    clear_current_handle();
    super::journal::ext4_journal_stop(&mut handle)?;
    result
}

fn ext4_rename_inner(
    fs: &Ext4FileSystem,
    old_dir_ino: u32,
    old_name: &[u8],
    new_dir_ino: u32,
    new_name: &[u8],
) -> Result<(), i32> {
    // Validate names (NAME_MAX; ENAMETOOLONG per Linux)
    if old_name.is_empty() || new_name.is_empty() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    if old_name.len() > 255 || new_name.len() > 255 {
        return Err(-(crate::errno::constants::ENAMETOOLONG as i32));
    }

    // Read parent directory inodes
    let old_dir_inode = super::inode::read_inode(fs, old_dir_ino)?;
    let new_dir_inode = super::inode::read_inode(fs, new_dir_ino)?;

    // Find old entry
    let (_, _, old_ino) = find_dir_entry(fs, &old_dir_inode, old_name)?;

    // Read the inode being renamed
    let old_inode = super::inode::read_inode(fs, old_ino)?;
    let old_is_dir = (old_inode.i_mode & S_IFMT) == S_IFDIR;

    // Determine file type for the new directory entry from the INODE MODE,
    // not the old binary dir-or-file guess — symlinks, devices and fifos
    // must keep their d_type (review 5.5: rename 保留原 file_type).
    let new_file_type = file_type_from_mode(old_inode.i_mode);

    // Renaming a directory into itself or its own subdirectory would
    // create a ".." cycle (review 5.5: rename 环检查错 — the old check only
    // compared names within the same directory). Walk the new parent's
    // ancestor chain; if it reaches the renamed directory, refuse.
    if old_is_dir && old_dir_ino != new_dir_ino {
        if new_dir_ino == old_ino || is_descendant_of(fs, new_dir_ino, old_ino) {
            return Err(errno::Errno::InvalidArgument.as_neg_i32());
        }
    }

    // Check if new name already exists
    let target_exists = find_dir_entry(fs, &new_dir_inode, new_name).ok();

    if let Some((target_dir_block, _, target_ino)) = target_exists {
        // Cannot rename to self
        if target_ino == old_ino {
            return Ok(());
        }

        let target_inode = super::inode::read_inode(fs, target_ino)?;
        let target_is_dir = (target_inode.i_mode & S_IFMT) == S_IFDIR;

        // Type checks
        if old_is_dir && !target_is_dir {
            return Err(errno::Errno::NotADirectory.as_neg_i32());
        }
        if !old_is_dir && target_is_dir {
            return Err(errno::Errno::IsADirectory.as_neg_i32());
        }
        if target_is_dir && !is_dir_empty(fs, &target_inode)? {
            return Err(errno::Errno::DirectoryNotEmpty.as_neg_i32());
        }

        // Delete existing target entry
        ext4_delete_entry_locked(fs, new_dir_ino, new_name)?;

        // CRASH-SAFETY (delete side, rename-replace, deferred): the target
        // entry's removal must be persisted BEFORE the inode/bitmap/block
        // frees below — same rationale as ext4_unlink_inner (a stale entry
        // naming a freed, reallocatable inode is the create-side ghost's
        // twin).
        let _post_capture = PostCaptureGuard::new(fs, Some(target_dir_block));

        // Clean up the replaced inode
        let mut target_mut = target_inode;
        if target_is_dir {
            // Decrement new parent's link count (was incremented by mkdir).
            // RE-READ first: ext4_delete_entry above may have updated the
            // on-disk parent (size/blocks); writing the stale snapshot
            // would roll that back (review EXT4-H7).
            let mut new_parent = super::inode::read_inode(fs, new_dir_ino)?;
            if new_parent.i_links_count > 0 {
                new_parent.i_links_count -= 1;
            }
            super::inode::write_inode_disk(fs, new_dir_ino, &new_parent)?;

            // Free target directory
            target_mut.i_links_count = 0;
            target_mut.i_dtime = 1;
            super::inode::write_inode_disk(fs, target_ino, &target_mut)?;
            free_inode(fs, target_ino)?;
            // a2: the replaced directory left its group.
            update_group_desc_used_dirs(fs, (target_ino - 1) / fs.inodes_per_group, -1);
            free_inode_blocks(fs, target_ino, &target_mut)?;
            // R107: erase the stale map (see erase_dead_inode_map).
            erase_dead_inode_map(fs, target_ino, &mut target_mut)?;
        } else {
            // Decrement link count of replaced file
            if target_mut.i_links_count > 0 {
                target_mut.i_links_count -= 1;
            }
            if target_mut.i_links_count == 0 {
                target_mut.i_dtime = 1;
                // R14-8 (F5, order fixed r17): persist the dead inode FIRST
                // (dtime set), then free blocks and the inode number — the
                // old order wrote the inode back AFTER freeing it (writing
                // a recycled inode / resurrecting freed-block pointers).
            }
            super::inode::write_inode_disk(fs, target_ino, &target_mut)?;
            if target_mut.i_links_count == 0 {
                free_inode_blocks(fs, target_ino, &target_mut)?;
                // R107: erase the stale map (see erase_dead_inode_map).
                erase_dead_inode_map(fs, target_ino, &mut target_mut)?;
                free_inode(fs, target_ino)?;
            }
        }
    }

    // Prevent renaming a directory into its own subdirectory
    if old_is_dir && old_dir_ino == new_dir_ino && old_name == new_name {
        return Ok(());
    }

    // Add new directory entry
    ext4_add_entry_locked(fs, new_dir_ino, new_name, old_ino, new_file_type)?;

    // Delete old directory entry
    ext4_delete_entry_locked(fs, old_dir_ino, old_name)?;

    // Update timestamp on renamed inode
    let sec = crate::drivers::rtc::wall_secs() as u32;
    let mut renamed_inode = old_inode;
    renamed_inode.i_ctime = sec;
    renamed_inode.i_mtime = sec;
    super::inode::write_inode_disk(fs, old_ino, &renamed_inode)?;

    // If renaming a directory, update parent link counts and ".." entry.
    // Both parents are RE-READ from disk here: ext4_add_entry /
    // ext4_delete_entry above may have grown the directories (new block,
    // i_size/i_block updates via write_inode_disk). Writing the snapshots
    // taken at function entry rolled those updates back — the entry in
    // the freshly allocated block got unlinked from the inode and the
    // rename silently lost the file (review EXT4-H7).
    if old_is_dir {
        let mut old_parent = super::inode::read_inode(fs, old_dir_ino)?;
        let mut new_parent = if old_dir_ino == new_dir_ino {
            old_parent
        } else {
            super::inode::read_inode(fs, new_dir_ino)?
        };

        if old_dir_ino != new_dir_ino {
            // Decrement old parent's link count
            if old_parent.i_links_count > 0 {
                old_parent.i_links_count -= 1;
            }
            // Increment new parent's link count
            new_parent.i_links_count += 1;

            // Update ".." entry in the renamed directory to point to new parent
            update_dotdot(fs, old_ino, new_dir_ino)?;
        }

        // Update timestamps on parent directories
        old_parent.i_ctime = sec;
        old_parent.i_mtime = sec;
        new_parent.i_ctime = sec;
        new_parent.i_mtime = sec;

        super::inode::write_inode_disk(fs, old_dir_ino, &old_parent)?;
        if old_dir_ino != new_dir_ino {
            super::inode::write_inode_disk(fs, new_dir_ino, &new_parent)?;
        }
    } else {
        // Update timestamps on parent directories for file rename
        let mut old_parent = super::inode::read_inode(fs, old_dir_ino)?;
        old_parent.i_ctime = sec;
        old_parent.i_mtime = sec;
        super::inode::write_inode_disk(fs, old_dir_ino, &old_parent)?;

        if old_dir_ino != new_dir_ino {
            let mut new_parent = super::inode::read_inode(fs, new_dir_ino)?;
            new_parent.i_ctime = sec;
            new_parent.i_mtime = sec;
            super::inode::write_inode_disk(fs, new_dir_ino, &new_parent)?;
        }
    }

    Ok(())
}

/// Update the ".." entry of a directory to point to a new parent
fn update_dotdot(fs: &Ext4FileSystem, dir_ino: u32, new_parent_ino: u32) -> Result<(), i32> {
    let dir_inode = super::inode::read_inode(fs, dir_ino)?;
    let block_size = fs.block_size as usize;

    // ".." is always the first entry in the first block
    let block_nr = get_dir_block_nr(fs, &dir_inode, 0)?;
    if block_nr == 0 {
        return Err(errno::Errno::IOError.as_neg_i32());
    }

    let mut block_data = {
        read_block_to_vec(fs.device, block_nr, block_size)?
    };

    // First entry is ".", second is ".."
    // Skip "." entry (at offset 0)
    let dot_rec_len = u16::from_le_bytes([block_data[4], block_data[5]]);
    let dotdot_offset = dot_rec_len as usize;

    // Verify this is ".." entry
    if block_data.len() < dotdot_offset + 8 {
        return Err(errno::Errno::IOError.as_neg_i32());
    }

    // Update inode number of ".." entry
    let new_parent_bytes = new_parent_ino.to_le_bytes();
    block_data[dotdot_offset] = new_parent_bytes[0];
    block_data[dotdot_offset + 1] = new_parent_bytes[1];
    block_data[dotdot_offset + 2] = new_parent_bytes[2];
    block_data[dotdot_offset + 3] = new_parent_bytes[3];

    // metadata_csum: finalize the dir block's checksum tail.
    dir_block_seal(fs, dir_ino, &mut block_data);

    // Write block back
    {
        write_block_from_vec(fs.device, block_nr, &block_data)?;
    }

    Ok(())
}
