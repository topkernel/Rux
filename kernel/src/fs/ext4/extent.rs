#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! ext4 extent tree support

use crate::errno;
use crate::fs::bio;

/// Extent header magic number
pub const EXT4_EXT_MAGIC: u16 = 0xF30A;

/// Extent header (in i_block or external block)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4ExtentHeader {
    /// Magic number (0xF30A)
    pub eh_magic: u16,
    /// Number of valid entries
    pub eh_entries: u16,
    /// Maximum number of entries that could follow
    pub eh_max: u16,
    /// Depth of extent tree (0 = leaf)
    pub eh_depth: u16,
    /// Generation number
    pub eh_generation: u32,
}

/// Extent entry (leaf node)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4Extent {
    /// First logical block covered by this extent
    pub ee_block: u32,
    /// Number of blocks covered by this extent
    pub ee_len: u16,
    /// High 16 bits of physical block
    pub ee_start_hi: u16,
    /// Low 32 bits of physical block
    pub ee_start_lo: u32,
}

impl Ext4Extent {
    /// Get the starting physical block number
    pub fn start_block(&self) -> u64 {
        ((self.ee_start_hi as u64) << 32) | (self.ee_start_lo as u64)
    }

    /// Get the length (number of blocks), masking the initialized flag
    /// (bit 15). ext4 on-disk encoding (fio-2x lane, 2026-11-17): an
    /// extent of EXACTLY 32768 blocks is stored as ee_len == 0x8000 —
    /// the masked length reads 0. Any file with a >=128 MiB contiguous
    /// run (dd/mkfs-created test images, big rootfs files) decoded as a
    /// zero-length "unwritten" extent: reads zero-filled real data and
    /// writes fell into the materialize/rebuild storm. 0x8000 exactly =
    /// WRITTEN 32768; > 0x8000 = unwritten (len = ee_len - 0x8000).
    pub fn length(&self) -> u16 {
        let l = self.ee_len & 0x7FFF;
        if l == 0 {
            0x8000
        } else {
            l
        }
    }

    /// ext4 encoding discipline: unwritten means ee_len STRICTLY above
    /// the 0x8000 max-written marker (see `length`).
    pub fn is_unwritten(&self) -> bool {
        self.ee_len > EXT4_EXT_UNWRITTEN
    }
}

/// Index entry (internal node)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Ext4ExtentIdx {
    /// Logical block covered by children
    pub ei_block: u32,
    /// Low 32 bits of child block
    pub ei_leaf_lo: u32,
    /// High 16 bits of child block
    pub ei_leaf_hi: u16,
    /// Reserved
    pub ei_unused: u16,
}

impl Ext4ExtentIdx {
    /// Get the child block number
    pub fn leaf_block(&self) -> u64 {
        ((self.ei_leaf_hi as u64) << 32) | (self.ei_leaf_lo as u64)
    }
}

/// Byte view of the root node's i_block array (INV-EXT-VIEW: same
/// 60-byte allocation, transmuted view in one place).
#[inline]
pub fn i_block_bytes(i_block: &[u32; 15]) -> &[u8] {
    // SAFETY: [u32; 15] and [u8; 60] are the same size and alignment
    // (4-byte aligned >= u8); the slice covers exactly the array.
    crate::fs::edges::struct_bytes(i_block)
}

/// Mutable twin of [`i_block_bytes`].
#[inline]
pub fn i_block_bytes_mut(i_block: &mut [u32; 15]) -> &mut [u8] {
    // SAFETY: as above; exclusive borrow.
    crate::fs::edges::struct_bytes_mut(i_block)
}

/// Mutable twin of [`get_extent_header`] (INV-EXT-VIEW: the single
/// transmute point is i_block_bytes_mut).
pub fn get_extent_header_mut(i_block: &mut [u32; 15]) -> &mut Ext4ExtentHeader {
    node_header_mut(i_block_bytes_mut(i_block))
}

/// Parse extent header from i_block array
pub fn get_extent_header(i_block: &[u32; 15]) -> &Ext4ExtentHeader {
    // i_block is 60 bytes; the header is 12 — node_header's size guard
    // is structurally satisfied (INV-EXT-VIEW).
    node_header(i_block_bytes(i_block))
}

/// Unwritten-extent flag (bit 15 of ee_len): the blocks are allocated in
/// the bitmap but their contents have NOT been materialized — reads must
/// be zero-filled without touching disk. fallocate(2) preallocation
/// creates these (Linux semantics); the first write converts them.
pub const EXT4_EXT_UNWRITTEN: u16 = 0x8000;

/// The extent trees against the readers that walk them without the ext4
/// big lock: direct reads, the probes of an indexed directory, the
/// kernel's readers of a file by path (a cached read takes the lock on
/// a miss). The reference serializes these with the inode's i_data_sem
/// (every ext4_map_blocks caller holds it for read or for write), so a
/// walk never sees a tree in the middle of a change. Rux's walkers take
/// no lock; they validate the walk instead, the reference's seqcount
/// discipline (i_size_seqlock, the dentry d_seq): the result of a walk
/// is used only when no tree changed while it ran.
///
/// One word. The low 32 bits count the tree-changing sections in
/// progress, the high 32 bits advance by one each time a section ends.
/// A reader loads the word, walks, loads it again, and keeps what it
/// read only when the word is the same and no section was in progress
/// at the start: a section that ran entirely inside the walk moved the
/// high half, one that was running shows in the low half.
///
/// What a reader would otherwise see: a root copied into the cached
/// inode one word at a time (an index entry read with another entry's
/// block number, an extent count of the new tree over the old tree's
/// entries), or a leaf block changed in place under its buffer. Both
/// end in a lookup error or in a block that is not the file's, and a
/// direct read of a file under write-back returned either (LTP dio_read;
/// the diostale probe).
pub(crate) static TREE_STATE: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Walk attempts a reader makes before it waits on the big lock for a
/// writer that stays active (an allocation, a truncate, a punch, a
/// rebuild). A section of an editor ends in microseconds. One that
/// reads metadata takes as long as the read does, and the reader would
/// spend the rest of its attempts for nothing: the section's task holds
/// the big lock until its change is complete, so the reader sleeps
/// there.
const TREE_READ_RETRIES: u32 = 2_000;

/// The attempts of a caller that cannot sleep. It may hold a spinlock
/// that the writer takes inside its section, so it must not wait the
/// writer out: past this it walks without the validation, as every walk
/// ran before there was one.
const TREE_READ_NOSLEEP_RETRIES: u32 = 200;

/// A tree-changing section: created by the code that changes an extent
/// tree (the extent engine's editors, the indirect-block engine's, the
/// publication of a root into its cached copy, the paths that hold a
/// tree between two edits of theirs), dropped when the change is
/// complete. The caller holds the ext4 big lock, and sections nest.
pub struct TreeWrite {
    /// The guard brackets a section of the creating task's work.
    _not_send: core::marker::PhantomData<*mut ()>,
}

impl TreeWrite {
    pub fn new() -> Self {
        TREE_STATE.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        TreeWrite {
            _not_send: core::marker::PhantomData,
        }
    }
}

impl Drop for TreeWrite {
    fn drop(&mut self) {
        // One section fewer and one generation further, in one step.
        TREE_STATE.fetch_add((1u64 << 32) - 1, core::sync::atomic::Ordering::SeqCst);
    }
}

/// Can this context wait on the big lock? A caller that holds a
/// spinlock, or runs with no task at all, must not sleep.
fn tree_read_can_wait() -> bool {
    crate::sched::current().is_some() && crate::interrupt::preempt::preempt_count() == 0
}

/// Run one tree walk and return its result only when no tree changed
/// from its start to its end.
///
/// A reader that may sleep ends on the big lock, so it holds nothing
/// that is taken under the big lock: a caller comes here with no lock,
/// with the mutation lock, or with the lock of the file description it
/// reads (the order the cached read keeps when it takes the big lock
/// on a miss). A caller that holds a spinlock, or runs with preemption
/// disabled, never waits for the writer (INV-LOCK-15).
pub fn tree_read<T>(walk: impl Fn() -> T) -> T {
    let can_wait = tree_read_can_wait();
    let budget = if can_wait {
        TREE_READ_RETRIES
    } else {
        TREE_READ_NOSLEEP_RETRIES
    };
    let mut retries = 0u32;
    loop {
        let before = TREE_STATE.load(core::sync::atomic::Ordering::SeqCst);
        if before as u32 == 0 {
            let out = walk();
            if TREE_STATE.load(core::sync::atomic::Ordering::SeqCst) == before {
                return out;
            }
        }
        // The caller holds the big lock: no other task can change a
        // tree now, and a section of its own is nothing to wait for.
        if super::EXT4_BIG_LOCK.is_held_by(crate::sched::get_current_pid()) {
            return walk();
        }
        retries += 1;
        if retries < budget {
            core::hint::spin_loop();
            continue;
        }
        if !can_wait {
            return walk();
        }
        // The writer is long or comes in waves. Every tree change runs
        // under the big lock; taken here, the walk runs on a quiet tree.
        let _quiet = super::EXT4_BIG_LOCK.lock();
        return walk();
    }
}

/// Map a logical block to (physical block, unwritten flag).
///
/// Returns `Ok((0, false))` for a hole (nothing allocated). Unwritten
/// blocks ARE allocated — the physical block is returned along with
/// `unwritten == true` so callers can zero-fill instead of reading
/// garbage from a never-materialized disk block.
pub fn ext4_ext_get_block_ex(
    fs: &crate::fs::ext4::Ext4FileSystem,
    ino: u32,
    i_block: &[u32; 15],
    logical_block: u64,
) -> Result<(u64, bool), i32> {
    let header = get_extent_header(i_block);

    // ext4:ext4_ext_map_blocks_enter — the extent-mapping funnel's
    // request (one block per call at this funnel; flags 0: Rux passes
    // no EXT4_GET_BLOCKS_* mask).
    if crate::trace::EVENT_EXT4_EXT_MAP_BLOCKS_ENTER.armed() {
        crate::trace::trace_ext4_ext_map_blocks_enter(
            super::dev_id(fs),
            ino as u64,
            logical_block as u32,
            1,
            0,
        );
    }
    let r = tree_read(|| ext4_ext_get_block_ex_inner(fs, i_block, logical_block));
    // ext4:ext4_ext_map_blocks_exit — the verdict: pblk/mflags/ret in
    // the reference's ext4_map_blocks return shape (1 mapped / 0 hole /
    // negative errno; unwritten extents map M|U with the real pblk).
    if crate::trace::EVENT_EXT4_EXT_MAP_BLOCKS_EXIT.armed() {
        let (pblk, len, mflags, ret) = match &r {
            Ok((b, unwritten)) => {
                if *b != 0 {
                    (*b, 1u32, if *unwritten { 0x810 } else { 0x10 }, 1i32)
                } else {
                    (0, 0, 0, 0)
                }
            }
            Err(e) => (0, 0, 0, *e),
        };
        crate::trace::trace_ext4_ext_map_blocks_exit(
            super::dev_id(fs),
            ino as u64,
            pblk,
            logical_block as u32,
            len,
            mflags,
            0,
            ret,
        );
    }
    r
}

/// Maximal mapped run covering `logical_block` (paired-test item 1,
/// 2026-11-17): returns `(physical start block, run length in blocks,
/// unwritten)`. The window `[logical_block, logical_block + len)` maps
/// one-to-one onto `[phys, phys + len)` — a whole extent resolved with
/// ONE tree walk, replacing the per-block `ext4_ext_get_block_ex` loop
/// that paid 1-2 cached breads per 4 KiB block on depth>=1 files (512
/// per 1 MiB direct read). Holes return `(0, tail_to_next_extent,
/// false)`; unwritten extents return the run with `unwritten = true`
/// (readers zero-fill, writers materialize per block).
pub fn ext4_ext_get_run(
    fs: &crate::fs::ext4::Ext4FileSystem,
    ino: u32,
    i_block: &[u32; 15],
    logical_block: u64,
) -> Result<(u64, u64, bool), i32> {
    tree_read(|| ext4_ext_get_run_impl(fs, ino, i_block, logical_block, false))
}

/// WRITE-side run resolver (fio-delalloc lane, 2026-11-18): identical walk
/// to `ext4_ext_get_run`, but an UNWRITTENT covering extent reports its
/// REAL physical run instead of phys 0 — the direct-write fast arm targets
/// unwritten extents directly (the reference kernel's DIO submits bios
/// over unwritten extents; the unwritten->written state conversion runs at
/// the write's completion, `ext4_ext_convert_unwritten`). READ callers
/// must keep using `ext4_ext_get_run` (unwritten reads zero-fill).
pub fn ext4_ext_get_run_write(
    fs: &crate::fs::ext4::Ext4FileSystem,
    ino: u32,
    i_block: &[u32; 15],
    logical_block: u64,
) -> Result<(u64, u64, bool), i32> {
    tree_read(|| ext4_ext_get_run_impl(fs, ino, i_block, logical_block, true))
}

fn ext4_ext_get_run_impl(
    fs: &crate::fs::ext4::Ext4FileSystem,
    ino: u32,
    i_block: &[u32; 15],
    logical_block: u64,
    for_write: bool,
) -> Result<(u64, u64, bool), i32> {
    let _ = ino;
    let header = get_extent_header(i_block);
    if header.eh_magic != EXT4_EXT_MAGIC || header.eh_entries > header.eh_max {
        return Err(errno::Errno::IOError.as_neg_i32());
    }

    // Root-node leaves only for depth 0; deep trees walk down.
    if header.eh_depth != 0 {
        // INV-EXT-VIEW: idx slice bounded by ROOT_NODE_CAP.
        let idxs = node_indices(
            i_block_bytes(i_block),
            core::cmp::min(header.eh_entries as usize, ROOT_NODE_CAP),
        );
        let mut child = 0u64;
        for idx in idxs {
            if logical_block >= idx.ei_block as u64 {
                child = idx.leaf_block();
            } else {
                break;
            }
        }
        if child == 0 {
            return Ok((0, 0, false));
        }
        return find_run_in_external_extent(fs, child, logical_block, 0, for_write);
    }

    let max_entries = (60 - core::mem::size_of::<Ext4ExtentHeader>())
        / core::mem::size_of::<Ext4Extent>();
    if header.eh_entries as usize > max_entries {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    // INV-EXT-VIEW: eh_entries validated against max_entries above.
    let entries = node_extents(i_block_bytes(i_block), header.eh_entries as usize);
    Ok(run_from_entries(entries, logical_block, for_write))
}

/// Binary search a leaf `entries` slice (sorted by ee_block) for the
/// entry covering `logical_block`. Returns the covering entry's index, or
/// the INVERSE index (bit 31 set, values are small) of the first entry
/// PAST `logical_block` (the hole-to-next-extent distance), or
/// u32::MAX when nothing lies ahead. Replaces the linear scans that made
/// every lookup of a fragmented tree O(entries) — the fsw br=25k-class
/// CPU burn on depth>=1 files (wrfsync lane, 2026-11-17).
#[inline]
fn search_extent_entry(entries: &[Ext4Extent], logical_block: u64) -> u32 {
    let mut lo = 0usize;
    let mut hi = entries.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if entries[mid].ee_block as u64 <= logical_block {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    // lo = first entry with ee_block > logical_block; lo-1 = candidate.
    if lo > 0 {
        let i = lo - 1;
        let start = entries[i].ee_block as u64;
        if logical_block < start + entries[i].length() as u64 {
            return i as u32;
        }
    }
    if lo < entries.len() {
        0x8000_0000 | lo as u32 // hole: index of the next entry, marked
    } else {
        u32::MAX // hole: nothing ahead
    }
}

/// Scan leaf `entries` for the extent covering `logical_block`; return
/// the maximal run from that point. Holes report the distance to the
/// next extent's start (length 0 means "nothing known ahead" — callers
/// re-resolve per block there).
#[inline]
fn run_from_entries(entries: &[Ext4Extent], logical_block: u64, for_write: bool) -> (u64, u64, bool) {
    let r = search_extent_entry(entries, logical_block);
    if r != u32::MAX && r & 0x8000_0000 == 0 {
        let ext = &entries[r as usize];
        let start = ext.ee_block as u64;
        let offset = logical_block - start;
        let unwritten = ext.is_unwritten();
        // READS of unwritten blocks zero-fill (callers treat phys 0 as a
        // hole-shaped stretch); the WRITE-side resolver (`for_write`) needs
        // the REAL physical run so a direct write can target unwritten
        // extents — the reference kernel's DIO shape (bios over unwritten
        // extents; state conversion at completion).
        let phys = if unwritten && !for_write { 0 } else { ext.start_block() + offset };
        let len = ext.length() as u64 - offset;
        return (phys, len, unwritten);
    }
    if r == u32::MAX {
        (0, 0, false)
    } else {
        let next = (r & 0x7FFF_FFFF) as usize;
        let next_start = entries[next].ee_block as u64;
        (0, next_start.saturating_sub(logical_block), false)
    }
}

/// Deep-tree run resolver: one walk per level, whole-extent verdict.
/// `block_num` must be a valid extent-tree block of this fs (walker
/// discipline); the on-disk views go through the INV-EXT-VIEW accessors.
fn find_run_in_external_extent(
    fs: &crate::fs::ext4::Ext4FileSystem,
    block_num: u64,
    logical_block: u64,
    depth: u32,
    for_write: bool,
) -> Result<(u64, u64, bool), i32> {
    if depth > 5 {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    // bh is pinned by bread; b_data is a block-sized slice.
    let bh =         bio::bread(fs.device, block_num).ok_or(errno::Errno::IOError.as_neg_i32())?
    ;
    let data = crate::fs::edges::bh_data(bh);
    {
        let header = node_header(data);
        if header.eh_magic != EXT4_EXT_MAGIC || header.eh_entries > header.eh_max {
            bio::brelse(bh);
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        let max_slots = (fs.block_size as usize - core::mem::size_of::<Ext4ExtentHeader>())
            / core::mem::size_of::<Ext4Extent>();
        if header.eh_max as usize > max_slots {
            bio::brelse(bh);
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        let result = if header.eh_depth == 0 {
            let entries = node_extents(data, header.eh_entries as usize);
            Ok(run_from_entries(entries, logical_block, for_write))
        } else {
            let indices = node_indices(data, header.eh_entries as usize);
            let mut child_block = 0u64;
            for idx in indices {
                if logical_block >= idx.ei_block as u64 {
                    child_block = idx.leaf_block();
                } else {
                    break;
                }
            }
            if child_block == 0 {
                Ok((0, 0, false))
            } else {
                find_run_in_external_extent(fs, child_block, logical_block, depth + 1, for_write)
            }
        };
        bio::brelse(bh);
        result
    }
}

fn ext4_ext_get_block_ex_inner(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &[u32; 15],
    logical_block: u64,
) -> Result<(u64, bool), i32> {
    let header = get_extent_header(i_block);

    if header.eh_magic != EXT4_EXT_MAGIC {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    if header.eh_entries > header.eh_max {
        return Err(errno::Errno::IOError.as_neg_i32());
    }

    // Root-node leaves only (same scope limit as ext4_ext_get_block for
    // depth > 0 trees created by foreign tools).
    if header.eh_depth != 0 {
        // Deep trees: resolve through the external walker, preserving the
        // unwritten flag (deep trees hold fallocate preallocations now).
        // INV-EXT-VIEW: idx slice bounded by ROOT_NODE_CAP.
        let idxs = node_indices(
            i_block_bytes(i_block),
            core::cmp::min(header.eh_entries as usize, ROOT_NODE_CAP),
        );
        let mut child = 0u64;
        for idx in idxs {
            if logical_block >= idx.ei_block as u64 {
                child = idx.leaf_block();
            } else {
                break;
            }
        }
        if child == 0 {
            return Ok((0, false));
        }
        // SAFETY: child is a valid extent-tree block (walker discipline).
        return  find_block_in_external_extent_ex(fs, child, logical_block, 0) ;
    }

    let max_entries = (60 - core::mem::size_of::<Ext4ExtentHeader>())
        / core::mem::size_of::<Ext4Extent>();
    if header.eh_entries as usize > max_entries {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    // INV-EXT-VIEW: eh_entries validated against max_entries above.
    let entries = node_extents(i_block_bytes(i_block), header.eh_entries as usize);

    for ext in entries {
        let start = ext.ee_block as u64;
        let end = start + ext.length() as u64;
        if logical_block >= start && logical_block < end {
            let offset = logical_block - start;
            let unwritten = ext.is_unwritten();
            return Ok((ext.start_block() + offset, unwritten));
        }
    }
    Ok((0, false))
}

/// Insert a WRITTEN extent entry covering [ee_block, ee_block+len) at
/// physical `phys`, keeping the root array sorted by ee_block, merging
/// with a logically+physically contiguous neighbor when possible.
///
/// Used by the write path when a write lands in a HOLE of an extent file
/// (ftruncate-grow then write): a block is allocated and mapped here.
/// Returns Err when the four root inline slots are exhausted.
fn insert_written_inline(
    i_block: &mut [u32; 15],
    ee_block: u64,
    phys: u64,
    len: u16,
) -> Result<(), i32> {
    let (magic, mut n_entries, eh_max, depth) = {
        let h = get_extent_header(i_block);
        (h.eh_magic, h.eh_entries, h.eh_max, h.eh_depth)
    };
    if magic != EXT4_EXT_MAGIC || depth != 0 {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    let max_entries = ((60 - core::mem::size_of::<Ext4ExtentHeader>())
        / core::mem::size_of::<Ext4Extent>()) as u16;
    if n_entries > eh_max.min(max_entries) {
        return Err(errno::Errno::IOError.as_neg_i32());
    }

    // Entry array after the 12-byte header in the 60-byte i_block;
    // count validated above (INV-EXT-VIEW).
    {
        let entries = node_extents_mut(i_block_bytes_mut(i_block), max_entries as usize);

        // Try merging with an adjacent entry first.
        for i in 0..n_entries as usize {
            let e = &mut entries[i];
            let start = e.ee_block as u64;
            let end = start + e.length() as u64;
            let e_unwritten = e.is_unwritten();
            // u15 headroom (append_node's discipline, review EXT4-MERGE):
            // ee_len's bit 15 is the unwritten flag, so a written extent
            // can cover at most 0x7FFF blocks. `ee_len += len` without
            // the check wraps a max-length extent into a ZERO-length
            // unwritten one (silent mapping loss). Guard failed = no
            // merge, fall through to a separate entry.
            let fits = e.length() as u64 + len as u64 <= 0x7FFE;
            // Extend a preceding written extent.
            if !e_unwritten && fits && end == ee_block && e.start_block() + e.length() as u64 == phys {
                e.ee_len += len;
                return Ok(());
            }
            // Extend a following written extent (ours ends where it starts).
            if !e_unwritten && fits && start == ee_block + len as u64 && phys + len as u64 == e.start_block() {
                e.ee_block = ee_block as u32;
                e.ee_start_hi = (phys >> 32) as u16;
                e.ee_start_lo = phys as u32;
                e.ee_len += len;
                return Ok(());
            }
        }

        // New entry: find the insertion slot (sorted by ee_block).
        if n_entries >= eh_max.min(max_entries) {
            return Err(errno::Errno::NoSpaceLeftOnDevice.as_neg_i32());
        }
        let mut slot = n_entries as usize;
        for i in 0..n_entries as usize {
            if (entries[i].ee_block as u64) > ee_block {
                slot = i;
                break;
            }
        }
        // Shift the tail right one slot.
        for i in (slot..n_entries as usize).rev() {
            entries[i + 1] = entries[i];
        }
        entries[slot] = Ext4Extent {
            ee_block: ee_block as u32,
            ee_len: len,
            ee_start_hi: (phys >> 32) as u16,
            ee_start_lo: phys as u32,
        };
        let hdr = node_header_mut(i_block_bytes_mut(i_block));
        n_entries += 1;
        hdr.eh_entries = n_entries;
    }
    Ok(())
}

/// Find physical block corresponding to logical block (using extent)
///
/// # Parameters
/// - `fs`: ext4 filesystem
/// - `i_block`: inode's i_block array
/// - `logical_block`: logical block number to find
///
/// # Returns
/// Physical block number, returns 0 if not found
pub fn ext4_ext_get_block(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &[u32; 15],
    logical_block: u64,
) -> Result<u64, i32> {
    let header = get_extent_header(i_block);

    // Verify magic
    if header.eh_magic != EXT4_EXT_MAGIC {
        return Err(errno::Errno::IOError.as_neg_i32());
    }

    // Validate eh_entries against eh_max
    if header.eh_entries > header.eh_max {
        return Err(errno::Errno::IOError.as_neg_i32());
    }

    tree_read(|| find_block_in_extent_tree(fs, i_block, logical_block))
}


/// Find logical block in extent tree
fn find_block_in_extent_tree(
    fs: &crate::fs::ext4::Ext4FileSystem,
    data: &[u32; 15],
    logical_block: u64,
) -> Result<u64, i32> {
    // INV-EXT-VIEW: i_block is 60 bytes (header 12 + entries).
    let header = node_header(i_block_bytes(data));

    if header.eh_depth == 0 {
        // Leaf node: search for extent in i_block array
        // Validate eh_entries: each entry is 12 bytes; after the 12-byte header,
        // at most (60 - 12) / 12 = 4 entries fit in i_block.
        let max_entries = (60 - core::mem::size_of::<Ext4ExtentHeader>()) / core::mem::size_of::<Ext4Extent>();
        if header.eh_entries as usize > max_entries {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        let entries = node_extents(i_block_bytes(data), header.eh_entries as usize);

        for ext in entries {
            let start = ext.ee_block as u64;
            let end = start + ext.length() as u64;

            if logical_block >= start && logical_block < end {
                // Found! Calculate offset
                let offset = logical_block - start;
                return Ok(ext.start_block() + offset);
            }
        }

        // Not found
        Ok(0)
    } else {
        // Internal node: read index entries and recurse
        // Validate eh_entries: index entries are 12 bytes each, exactly like
        // leaf extents, so at most (60 - 12) / 12 = 4 fit in i_block. eh_max
        // comes from disk too and cannot be trusted on its own.
        let max_entries = (60 - core::mem::size_of::<Ext4ExtentHeader>())
            / core::mem::size_of::<Ext4ExtentIdx>();
        if header.eh_entries as usize > max_entries {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        // INV-EXT-VIEW: eh_entries validated above against max_entries.
        let indices = node_indices(i_block_bytes(data), header.eh_entries as usize);

        let mut child_block = 0u64;
        for idx in indices {
            if logical_block >= idx.ei_block as u64 {
                child_block = idx.leaf_block();
            } else {
                break;
            }
        }

        if child_block == 0 {
            return Ok(0);
        }

        find_block_in_external_extent(fs, child_block, logical_block)
    }
}

/// Like find_block_in_external_extent but also reports the UNWRITTEN
/// flag of the covering extent (deep trees can hold fallocate
/// preallocations — reads of those must zero-fill, not hit disk).
fn find_block_in_external_extent_ex(
    fs: &crate::fs::ext4::Ext4FileSystem,
    block_num: u64,
    logical_block: u64,
    depth: u32,
) -> Result<(u64, bool), i32> {
    if depth > 5 {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    // SAFETY: bio::bread returns a valid buffer_head; casts below stay
    // within the block-sized b_data.
    // The read edge owns brelse on EVERY path; the recursion nests one
    // buffer per level (each bread pins independently, as before).
    bio::with_block(fs.device, block_num, |data| -> Result<(u64, bool), i32> {
        let header = node_header(data);
        if header.eh_magic != EXT4_EXT_MAGIC
            || header.eh_entries > header.eh_max
        {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        let max_slots = (fs.block_size as usize - core::mem::size_of::<Ext4ExtentHeader>())
            / core::mem::size_of::<Ext4Extent>();
        if header.eh_max as usize > max_slots {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        if header.eh_depth == 0 {
            let entries = node_extents(data, header.eh_entries as usize);
            // Binary search (entries sorted by ee_block): O(log n) per
            // lookup instead of the linear scan (wrfsync lane).
            let r = search_extent_entry(entries, logical_block);
            if r != u32::MAX && r & 0x8000_0000 == 0 {
                let ext = &entries[r as usize];
                let offset = logical_block - ext.ee_block as u64;
                Ok((ext.start_block() + offset, ext.is_unwritten()))
            } else {
                Ok((0u64, false))
            }
        } else {
            let indices = node_indices(data, header.eh_entries as usize);
            let mut child_block = 0u64;
            for idx in indices {
                if logical_block >= idx.ei_block as u64 {
                    child_block = idx.leaf_block();
                } else {
                    break;
                }
            }
            if child_block == 0 {
                Ok((0, false))
            } else {
                find_block_in_external_extent_ex(fs, child_block, logical_block, depth + 1)
            }
        }
    })
    .unwrap_or_else(|| Err(errno::Errno::IOError.as_neg_i32()))
}

/// What one extent-tree node holds for a logical block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtentNodeStep {
    /// Nothing at or below this node covers it: a leaf with no matching
    /// extent, or an index whose first entry starts above it.
    Hole,
    /// A leaf node: the physical block that maps to it.
    Mapped(u64),
    /// An index node: the child block that holds the next node.
    Child(u64),
}

/// ext4 extent trees are at most 5 levels deep (EXT4_MAX_EXTENT_DEPTH).
const MAX_EXTENT_DEPTH: u32 = 5;

/// Read one extent-tree node (`data`: one block) and say what it holds
/// for `logical_block`. Both count fields come from disk and may be
/// forged on a corrupted image: eh_entries is bounded by eh_max, and
/// eh_max by the block's entry capacity ((block_size - 12) / 12 slots).
///
/// The node is read through typed views of its bytes (the header, then
/// the entries), which is sound only over a buffer aligned like the
/// on-disk structures. Every reader hands in a block buffer, which is;
/// a buffer shifted off that alignment is not a node and answers EIO
/// before any view of it is formed.
pub(crate) fn extent_node_step(
    data: &[u8],
    logical_block: u64,
    block_size: usize,
) -> Result<ExtentNodeStep, i32> {
    if !node_aligned(data) {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    let header = node_header(data);

    if header.eh_magic != EXT4_EXT_MAGIC {
        return Err(errno::Errno::IOError.as_neg_i32());
    }

    let max_slots = (block_size - core::mem::size_of::<Ext4ExtentHeader>())
        / core::mem::size_of::<Ext4Extent>();
    if header.eh_entries > header.eh_max || header.eh_max as usize > max_slots {
        return Err(errno::Errno::IOError.as_neg_i32());
    }

    if header.eh_depth == 0 {
        // Leaf node: the extent covering the logical block is the answer.
        // The step loses the unwritten flag; callers that need it use
        // find_block_in_external_extent_ex.
        for ext in node_extents(data, header.eh_entries as usize) {
            let start = ext.ee_block as u64;
            let end = start + ext.length() as u64;

            if logical_block >= start && logical_block < end {
                let offset = logical_block - start;
                return Ok(ExtentNodeStep::Mapped(ext.start_block() + offset));
            }
        }

        Ok(ExtentNodeStep::Hole)
    } else {
        // Index node: the last entry starting at or below the logical
        // block names the child that holds the answer.
        let mut child_block = 0u64;
        for idx in node_indices(data, header.eh_entries as usize) {
            if logical_block >= idx.ei_block as u64 {
                child_block = idx.leaf_block();
            } else {
                break;
            }
        }

        if child_block == 0 {
            Ok(ExtentNodeStep::Hole)
        } else {
            Ok(ExtentNodeStep::Child(child_block))
        }
    }
}

/// Walk the extent-tree nodes below the root, starting at `block`: an
/// index node names the node to read next and a leaf node answers (the
/// physical block, or 0 for a hole). `read` returns the node stored at a
/// block number, None for a block that cannot be read or parsed. A walk
/// deeper than MAX_EXTENT_DEPTH levels is on-disk corruption or a block
/// cycle: EIO.
pub(crate) fn walk_extent_blocks(
    block: u64,
    read: impl Fn(u64) -> Option<ExtentNodeStep>,
) -> Result<u64, i32> {
    let mut current = block;
    for _ in 0..MAX_EXTENT_DEPTH {
        match read(current) {
            Some(ExtentNodeStep::Mapped(phys)) => return Ok(phys),
            Some(ExtentNodeStep::Hole) => return Ok(0),
            Some(ExtentNodeStep::Child(child)) => current = child,
            None => return Err(errno::Errno::IOError.as_neg_i32()),
        }
    }
    Err(errno::Errno::IOError.as_neg_i32())
}

/// Read extent from external block and find logical block. The walk
/// reads one node at a time: with_block pins the block for the step and
/// releases it before the child is read.
fn find_block_in_external_extent(
    fs: &crate::fs::ext4::Ext4FileSystem,
    block_num: u64,
    logical_block: u64,
) -> Result<u64, i32> {
    let block_size = fs.block_size as usize;
    walk_extent_blocks(block_num, |block| {
        bio::with_block(fs.device, block, |data| {
            extent_node_step(data, logical_block, block_size)
        })
        .and_then(|step| step.ok())
    })
}

// ============================================================================
// Multi-level extent tree (external index/leaf nodes)
//
// The root node lives in inode.i_block (60 bytes = 4 entries max). Real
// Linux ext4 grows the tree into external 4KB nodes as soon as the root
// overflows. Before this engine existed, every extent writer refused at 4
// entries with ENOSPC — on a fragmented filesystem a large fallocate
// (LTP tst_acquire_device preallocates a 300MB scratch image) failed
// MIDWAY, leaving a partial file LTP never cleans; a few such files drove
// the whole filesystem into ENOSPC and every later mkdir/mknod/write in
// the sweep chunk failed (the r3 mkdir04/mkdir05/mkdirat01/mknod02/
// mknodat01/lseek07 regression family).
//
// All writers append at the LOGICAL END (files grow forward), so the
// engine implements the ext4 rightmost-split strategy: a full node splits
// off a new rightmost sibling instead of rebalancing the whole tree.
// ============================================================================

/// A materialized extent entry (unwritten flag carried separately from
/// the u15 length field).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawExtent {
    pub ee_block: u32,
    pub phys: u64,
    pub len: u16,
    pub unwritten: bool,
}

impl RawExtent {
    pub fn end(&self) -> u64 {
        self.ee_block as u64 + self.len as u64
    }

    fn from_disk(e: &Ext4Extent) -> Self {
        RawExtent {
            ee_block: e.ee_block,
            phys: e.start_block(),
            len: e.length(),
            unwritten: e.is_unwritten(),
        }
    }

    fn to_disk(&self) -> Ext4Extent {
        Ext4Extent {
            ee_block: self.ee_block,
            ee_len: if self.unwritten { self.len | EXT4_EXT_UNWRITTEN } else { self.len },
            ee_start_hi: (self.phys >> 32) as u16,
            ee_start_lo: self.phys as u32,
        }
    }
}

/// Root-node capacity: (60 - 12) / 12 inline entries.
const ROOT_NODE_CAP: usize = 4;

/// A child-pointer split propagated to the parent after a node split.
struct SplitIdx {
    ei_block: u32,
    child: u64,
}

/// External-node capacity for this filesystem's block size.
fn external_node_cap(fs: &crate::fs::ext4::Ext4FileSystem) -> usize {
    ((fs.block_size as usize - core::mem::size_of::<Ext4ExtentHeader>())
        / core::mem::size_of::<Ext4Extent>()) as usize
}

// Header/entries accessors over a raw node buffer (root 60B or 4KB node).
//
// INV-EXT-VIEW (unsafe-slim round 2): these are the typed on-disk views
// the whole file routes through — each accessor bounds-guards its cast.
// Callers validate eh_entries against the node capacity beforehand (the
// tree walkers' standing checks); the guards only fire where the
// previous open-coded casts read out of bounds (UB, corrupt-disk class).
// The header accessors assert the 12-byte minimum: every caller passes
// an i_block (60 B) or a full block, and a too-small buffer was UB
// before, not a value path.
//
// The views also need the buffer aligned like the on-disk fields (the
// u32 of an entry). That holds for every buffer the readers pass (a
// block buffer, the u32-aligned i_block array); `node_aligned` is the
// check for a byte buffer of unknown origin, used by `extent_node_step`.

/// Is `data` aligned the way an on-disk node is (the alignment of its
/// widest field)? A typed view of it may be formed only then.
fn node_aligned(data: &[u8]) -> bool {
    let need = core::mem::align_of::<Ext4ExtentHeader>()
        .max(core::mem::align_of::<Ext4Extent>())
        .max(core::mem::align_of::<Ext4ExtentIdx>());
    data.as_ptr() as usize & (need - 1) == 0
}

fn node_header(data: &[u8]) -> &Ext4ExtentHeader {
    assert!(
        data.len() >= core::mem::size_of::<Ext4ExtentHeader>(),
        "extent node buffer smaller than its header"
    );
    // repr(C) on-disk layout; size asserted above, alignment is the
    // caller's (see `node_aligned`).
    crate::fs::edges::raw_ref(data.as_ptr() as *const Ext4ExtentHeader)
}

fn node_header_mut(data: &mut [u8]) -> &mut Ext4ExtentHeader {
    assert!(
        data.len() >= core::mem::size_of::<Ext4ExtentHeader>(),
        "extent node buffer smaller than its header"
    );
    // repr(C) on-disk layout; size asserted above.
    crate::fs::edges::raw_mut(data.as_mut_ptr() as *mut Ext4ExtentHeader)
}

/// INV-EXT4-IBLOCK-HDR (unsafe-slim r3c): typed header views of an
/// extent-file 60-byte i_block array — the cached `Ext4Inode.block` and
/// the on-disk `i_block` share the layout. The 12-byte repr(C) header is
/// in-bounds, and the array's u32 alignment implies the header's u16
/// alignment. Replaces the per-site `as_mut_ptr() as *mut Ext4ExtentHeader`
/// casts (3 in file.rs, 2 in namei.rs).
pub fn iblock_header(i_block: &[u32; 15]) -> &Ext4ExtentHeader {
    // SAFETY: INV-EXT4-IBLOCK-HDR above (size and alignment hold by
    // layout; the byte view of a [u32; 15] is its own representation).
    crate::fs::edges::raw_ref(core::ptr::from_ref(i_block) as *const Ext4ExtentHeader)
}

/// Exclusive twin of [`iblock_header`].
pub fn iblock_header_mut(i_block: &mut [u32; 15]) -> &mut Ext4ExtentHeader {
    // SAFETY: INV-EXT4-IBLOCK-HDR above.
    crate::fs::edges::raw_mut(core::ptr::from_mut(i_block) as *mut Ext4ExtentHeader)
}

/// Exclusive view of extent entry `index` following the header in an
/// i_block array (bounds: header + (index+1) entries must fit the 60 B
/// array). INV-EXT4-IBLOCK-HDR family.
pub fn iblock_extent_mut(i_block: &mut [u32; 15], index: usize) -> Option<&mut Ext4Extent> {
    let off = core::mem::size_of::<Ext4ExtentHeader>()
        + index.checked_mul(core::mem::size_of::<Ext4Extent>())?;
    if off + core::mem::size_of::<Ext4Extent>() > core::mem::size_of::<u32>() * 15 {
        return None;
    }
    // Bounds checked above; the u32-array's alignment covers
    // Ext4Extent's (the shared header-view edge).
    crate::net::buffer::hdr_view_mut::<Ext4Extent>(
        crate::safety::bytes::bytes_of_mut(i_block)[off..].as_mut(),
    )
}

fn node_extents(data: &[u8], count: usize) -> &[Ext4Extent] {
    let need =
        core::mem::size_of::<Ext4ExtentHeader>() + count * core::mem::size_of::<Ext4Extent>();
    if count == 0 || data.len() < need {
        return &[];
    }
    // repr(C) layout; bounds checked above.
    crate::fs::edges::slice_cast_at::<Ext4Extent>(
        data,
        core::mem::size_of::<Ext4ExtentHeader>(),
        count,
    )
}

fn node_extents_mut(data: &mut [u8], count: usize) -> &mut [Ext4Extent] {
    let need =
        core::mem::size_of::<Ext4ExtentHeader>() + count * core::mem::size_of::<Ext4Extent>();
    if count == 0 || data.len() < need {
        return &mut [];
    }
    // repr(C) layout; bounds checked above.
    crate::fs::edges::slice_cast_at_mut::<Ext4Extent>(
        data,
        core::mem::size_of::<Ext4ExtentHeader>(),
        count,
    )
}

fn node_indices(data: &[u8], count: usize) -> &[Ext4ExtentIdx] {
    let need =
        core::mem::size_of::<Ext4ExtentHeader>() + count * core::mem::size_of::<Ext4ExtentIdx>();
    if count == 0 || data.len() < need {
        return &[];
    }
    // repr(C) layout; bounds checked above.
    crate::fs::edges::slice_cast_at::<Ext4ExtentIdx>(
        data,
        core::mem::size_of::<Ext4ExtentHeader>(),
        count,
    )
}

fn node_indices_mut(data: &mut [u8], count: usize) -> &mut [Ext4ExtentIdx] {
    let need =
        core::mem::size_of::<Ext4ExtentHeader>() + count * core::mem::size_of::<Ext4ExtentIdx>();
    if count == 0 || data.len() < need {
        return &mut [];
    }
    // repr(C) layout; bounds checked above.
    crate::fs::edges::slice_cast_at_mut::<Ext4ExtentIdx>(
        data,
        core::mem::size_of::<Ext4ExtentHeader>(),
        count,
    )
}

/// Allocate one metadata (index/leaf) block, zero it, and account the
/// sectors into `meta_sectors`.
fn alloc_meta_block(
    fs: &crate::fs::ext4::Ext4FileSystem,
    near_phys: u64,
    meta_sectors: &mut u64,
) -> Result<u64, i32> {
    let allocator = crate::fs::ext4::allocator::BlockAllocator::new(fs);
    let goal = if fs.blocks_per_group > 0 {
        ((near_phys / fs.blocks_per_group as u64) as u32).min(fs.group_count.saturating_sub(1))
    } else {
        0
    };
    let blk = allocator.alloc_block(goal)?;
    *meta_sectors += (fs.block_size / 512) as u64;
    // Zero the fresh metadata block (the sync edge owns the protocol).
    bio::with_block_mut(fs.device, blk, |data, _| {
        data.fill(0);
        Ok(())
    })?;
    Ok(blk)
}

/// Read one external node into a fresh buffer. `blk` is a valid
/// filesystem block number on fs.device.
fn read_node(
    fs: &crate::fs::ext4::Ext4FileSystem,
    blk: u64,
) -> Result<alloc::vec::Vec<u8>, i32> {
    // bh pinned by bread; b_data is a block-sized slice.
    let bh = bio::bread(fs.device, blk).ok_or(errno::Errno::IOError.as_neg_i32())?;
    let data = crate::fs::edges::bh_data(bh).clone();
    bio::brelse(bh);
    Ok(data)
}

/// Write one external node back to disk (dirty + sync). When the fs has
/// metadata_csum, the extent-tree tail checksum is (re)computed first:
/// Linux's __ext4_ext_check rejects any non-root extent block whose
/// ext4_extent_tail.et_checksum does not verify ("extent tree corrupted",
/// -EFSBADCRC), which killed the reference kernel's boot on a
/// Rux-populated userdata (why-slow lane, wsref1: SaInit0 EIO storm).
/// Coverage block[0..len-4] equals Linux's EXT4_EXTENT_TAIL_OFFSET(eh)
/// because external_node_cap derives eh_max the same way ((block_size-12)
/// /12 entries => tail lands at 12+eh_max*12 == block_size-4). The seed
/// is the per-inode chain (sb csum seed -> ino -> i_generation), supplied
/// by the caller via `csum_seed`. The READ side stays permissive (no
/// verify): images written by pre-fix kernels carry zero tails and must
/// keep working on Rux.
/// `blk` is a valid filesystem block; data.len() == fs.block_size.
fn write_node(
    fs: &crate::fs::ext4::Ext4FileSystem,
    blk: u64,
    data: &[u8],
    csum_seed: u32,
) -> Result<(), i32> {
    // Family b (ext4-corrupt lane): register the node buffer with the
    // current jbd2 handle so it persists at this operation's commit
    // TOGETHER with the root (inode table), the allocation bitmaps and
    // the group descriptors. The old deferred-only path left freshly
    // written tree nodes dirty-in-cache until an out-of-band drain —
    // while the bitmap registration made their BITS durable at every
    // op's commit — so a hard kill left roots pointing at zeroed
    // blocks (g1 cook: 18 inodes with bad-magic-0 nodes; e2fsck
    // "invalid extent node"). Linux journals extent tree blocks the
    // same way (they are metadata).
    if fs.metadata_csum && data.len() >= 4 {
        let mut sealed = alloc::vec::Vec::from(data);
        crate::fs::ext4::csum::extent_block_csum_set(csum_seed, &mut sealed);
        return bio::with_block_mut(fs.device, blk, |data, _| {
            data.copy_from_slice(&sealed);
            Ok(())
        });
    }
    bio::with_block_mut(fs.device, blk, |block_data, _| {
        block_data.copy_from_slice(data);
        Ok(())
    })
}

/// Initialize an empty node header in `data` (already zeroed).
fn init_node_header(data: &mut [u8], depth: u16, cap: u16) {
    let h = node_header_mut(data);
    h.eh_magic = EXT4_EXT_MAGIC;
    h.eh_entries = 0;
    h.eh_max = cap;
    h.eh_depth = depth;
    h.eh_generation = 0;
}

/// Recursive append into the subtree rooted at the node held in `data`.
///
/// `depth == 0` treats the node as a leaf, `depth >= 1` as an index.
/// Returns `Ok(Some(split))` when a new rightmost sibling was created and
/// the PARENT must insert `split`; `Ok(None)` when the entry was placed
/// (data mutated in place — caller persists external nodes itself).
fn append_node(
    fs: &crate::fs::ext4::Ext4FileSystem,
    data: &mut [u8],
    cap: usize,
    depth: u16,
    e: &RawExtent,
    meta_sectors: &mut u64,
    csum_seed: u32,
) -> Result<Option<SplitIdx>, i32> {
    if depth == 0 {
        let n = node_header(data).eh_entries as usize;
        if n > cap {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        // Merge with the last entry (same state, logical+physical
        // contiguity, u15 headroom).
        if n > 0 {
            // n <= cap entries fit in the buffer per the caller's
            // contract (root 60B/4, external block_size/cap).
            let last = &mut node_extents_mut(data, cap)[n - 1];
            let last_raw = RawExtent::from_disk(last);
            if last_raw.end() == e.ee_block as u64
                && last_raw.phys + last_raw.len as u64 == e.phys
                && last_raw.unwritten == e.unwritten
                && last_raw.len as u64 + e.len as u64 <= 0x7FFE
            {
                last.ee_len = (last_raw.len + e.len) | if e.unwritten { EXT4_EXT_UNWRITTEN } else { 0 };
                return Ok(None);
            }
        }
        if n < cap {
            // slot n < cap is within the buffer contract.
            let slot = &mut node_extents_mut(data, cap)[n];
            *slot = e.to_disk();
            node_header_mut(data).eh_entries = (n + 1) as u16;
            return Ok(None);
        }
        // Leaf full: new rightmost sibling leaf holding just `e`.
        let blk = alloc_meta_block(fs, e.phys, meta_sectors)?;
        let mut nd = alloc::vec![0u8; fs.block_size as usize];
        // The sibling is a FULL-SIZE external node: its eh_max must be the
        // external capacity, NOT this node's `cap`. When the split fired
        // on the inline root (cap=4), the sibling went to disk with
        // eh_max=4; later appends descend with external_node_cap and grew
        // the entry count past the stored max (entries=5 > max=4), and
        // every subsequent read of the node failed validation with EIO —
        // writes into fallocate-preallocated files past the first tree
        // promotion died (LTP mkfs-on-loop, the access04/acct01 chain).
        let ext_cap = external_node_cap(fs);
        init_node_header(&mut nd, 0, ext_cap as u16);
        // SAFETY: fresh block-size buffer with ext_cap entries fitting.
         node_extents_mut(&mut nd, ext_cap)[0] = e.to_disk() ;
        node_header_mut(&mut nd).eh_entries = 1;
        // SAFETY: blk was just allocated (valid fs block).
        write_node(fs, blk, &nd, csum_seed)?;
        Ok(Some(SplitIdx { ei_block: e.ee_block, child: blk }))
    } else {
        let n = node_header(data).eh_entries as usize;
        if n == 0 || n > cap {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        // SAFETY: index entries fit per the buffer contract.
        let idxs = node_indices(data, cap);
        let (last_child, _last_ei) = (idxs[n - 1].leaf_block(), idxs[n - 1].ei_block);
        // SAFETY: last_child is a valid fs block read from the index node.
        let mut child =  read_node(fs, last_child)? ;
        match append_node(fs, &mut child, external_node_cap(fs), depth - 1, e, meta_sectors, csum_seed)? {
            None => {
                // SAFETY: last_child valid.
                write_node(fs, last_child, &child, csum_seed)?;
                Ok(None)
            }
            Some(split) => {
                if n < cap {
                    // SAFETY: slot n < cap within contract.
                                            let slot = &mut node_indices_mut(data, cap)[n];
                        slot.ei_block = split.ei_block;
                        slot.ei_leaf_lo = split.child as u32;
                        slot.ei_leaf_hi = (split.child >> 32) as u16;
                        slot.ei_unused = 0;
                    
                    node_header_mut(data).eh_entries = (n + 1) as u16;
                    Ok(None)
                } else {
                    // Index full: new rightmost sibling index node with
                    // just the split child. Same eh_max discipline as the
                    // leaf split above: the sibling is a full-size external
                    // node even when THIS node is the 4-slot inline root.
                    let blk = alloc_meta_block(fs, split.child, meta_sectors)?;
                    let mut nd = alloc::vec![0u8; fs.block_size as usize];
                    let ext_cap = external_node_cap(fs);
                    init_node_header(&mut nd, depth, ext_cap as u16);
                    // SAFETY: fresh block-size buffer, ext_cap entries fit.
                                            let slot = &mut node_indices_mut(&mut nd, ext_cap)[0];
                        slot.ei_block = split.ei_block;
                        slot.ei_leaf_lo = split.child as u32;
                        slot.ei_leaf_hi = (split.child >> 32) as u16;
                        slot.ei_unused = 0;
                    
                    node_header_mut(&mut nd).eh_entries = 1;
                    // SAFETY: blk just allocated.
                    write_node(fs, blk, &nd, csum_seed)?;
                    Ok(Some(SplitIdx { ei_block: split.ei_block, child: blk }))
                }
            }
        }
    }
}

/// Append one extent at the logical end of the tree rooted in `i_block`,
/// growing the tree into external nodes (depth increases) as needed.
///
/// `meta_sectors` accumulates the 512-byte sectors of index/leaf metadata
/// blocks allocated (the caller adds them to i_blocks).
pub fn ext4_ext_append(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &mut [u32; 15],
    e: &RawExtent,
    meta_sectors: &mut u64,
    csum_seed: u32,
) -> Result<(), i32> {
    let _tree = crate::fs::ext4::extent::TreeWrite::new();
    // Work on a byte image of the 60-byte root.
    let mut root = alloc::vec![0u8; 60];
    root.copy_from_slice(crate::fs::edges::struct_bytes(i_block));
    let depth = node_header(&root).eh_depth;
    if node_header(&root).eh_magic != EXT4_EXT_MAGIC {
        init_node_header(&mut root, 0, ROOT_NODE_CAP as u16);
    }

    match append_node(fs, &mut root, ROOT_NODE_CAP, depth, e, meta_sectors, csum_seed)? {
        None => {}
        Some(split) => {
            // The root itself overflowed. Promote: move the current root
            // content down into a fresh node and install a new root above
            // it, then place the split child.
            let old_depth = depth;
            let old_cap = ROOT_NODE_CAP as u16;
            let down = alloc_meta_block(fs, split.child, meta_sectors)?;
            let mut down_data = alloc::vec![0u8; fs.block_size as usize];
            down_data[..60].copy_from_slice(&root);
            // Fix eh_max for the larger node (entries stay valid — same
            // layout, more slots).
            node_header_mut(&mut down_data).eh_max = external_node_cap(fs) as u16;
            // SAFETY: down just allocated.
            write_node(fs, down, &down_data, csum_seed)?;
            let new_depth = old_depth + 1;
            init_node_header(&mut root, new_depth, old_cap);
            // SAFETY: root 60B holds 4 index entries per contract.
                            let first_ei = if old_depth == 0 {
                    // Downgraded leaf: first index key = first extent's ee_block.
                    let n = node_header(&down_data).eh_entries as usize;
                    if n == 0 { e.ee_block } else { node_extents(&down_data, external_node_cap(fs))[0].ee_block }
                } else {
                    let n = node_header(&down_data).eh_entries as usize;
                    if n == 0 { e.ee_block } else { node_indices(&down_data, external_node_cap(fs))[0].ei_block }
                };
                let slot = &mut node_indices_mut(&mut root, ROOT_NODE_CAP)[0];
                slot.ei_block = first_ei;
                slot.ei_leaf_lo = down as u32;
                slot.ei_leaf_hi = (down >> 32) as u16;
                slot.ei_unused = 0;
                let slot2 = &mut node_indices_mut(&mut root, ROOT_NODE_CAP)[1];
                slot2.ei_block = split.ei_block;
                slot2.ei_leaf_lo = split.child as u32;
                slot2.ei_leaf_hi = (split.child >> 32) as u16;
                slot2.ei_unused = 0;
            
            node_header_mut(&mut root).eh_entries = 2;
        }
    }

    // Copy the root image back into i_block: same-size copy (60 bytes).
    crate::fs::edges::kcopy(i_block.as_mut_ptr() as *mut u8, 0, root.as_ptr(), 0, 60);
    Ok(())
}

/// Gather every leaf extent of the tree in logical order.
pub fn ext4_ext_gather(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &[u32; 15],
) -> Result<alloc::vec::Vec<RawExtent>, i32> {
    let mut out = alloc::vec::Vec::new();
    let root = i_block_bytes(i_block);
    let h = node_header(root);
    if h.eh_magic != EXT4_EXT_MAGIC {
        return Ok(out);
    }
    // SAFETY: root node access bounded by ROOT_NODE_CAP (60 bytes).
            gather_node(fs, root, ROOT_NODE_CAP, h.eh_depth, &mut out)?;
    
    Ok(out)
}

/// SAFETY: data holds cap 12-byte entries after the header.
fn gather_node(
    fs: &crate::fs::ext4::Ext4FileSystem,
    data: &[u8],
    cap: usize,
    depth: u16,
    out: &mut alloc::vec::Vec<RawExtent>,
) -> Result<(), i32> {
    let h = node_header(data);
    let n = h.eh_entries as usize;
    if n > cap {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    if depth == 0 {
        for e in node_extents(data, n) {
            out.push(RawExtent::from_disk(e));
        }
        return Ok(());
    }
    for idx in node_indices(data, n) {
        let child = read_node(fs, idx.leaf_block())?;
        let ch = node_header(&child);
        if ch.eh_magic != EXT4_EXT_MAGIC {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        gather_node(fs, &child, external_node_cap(fs), ch.eh_depth, out)?;
    }
    Ok(())
}

/// R108 (fi-fix-verify, crash-ordering): collect the tree's metadata
/// block numbers WITHOUT freeing them. The truncate/punch paths must not
/// clear an old tree's bitmap bits while the on-disk root still points
/// at that tree — the free is deferred until the rebuilt root is durable
/// (see ext4_ext_rebuild_deferred).
pub fn ext4_ext_collect_index_blocks(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &[u32; 15],
    deferred: &mut alloc::vec::Vec<u64>,
) -> Result<(), i32> {
    let root = i_block_bytes(i_block);
    let h = node_header(root);
    if h.eh_magic != EXT4_EXT_MAGIC || h.eh_depth == 0 {
        return Ok(());
    }
    // SAFETY: root node access bounded by ROOT_NODE_CAP.
    collect_index_node(fs, root, ROOT_NODE_CAP, h.eh_depth, deferred)
}

/// Collecting twin of free_index_node (same walk, no allocator free).
/// SAFETY: data holds cap 12-byte entries after the header.
fn collect_index_node(
    fs: &crate::fs::ext4::Ext4FileSystem,
    data: &[u8],
    cap: usize,
    depth: u16,
    deferred: &mut alloc::vec::Vec<u64>,
) -> Result<(), i32> {
    let h = node_header(data);
    let n = h.eh_entries as usize;
    if n > cap {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    for idx in node_indices(data, n) {
        let child_blk = idx.leaf_block();
        if depth >= 2 {
            let child = read_node(fs, child_blk)?;
            let ch = node_header(&child);
            if ch.eh_magic != EXT4_EXT_MAGIC {
                return Err(errno::Errno::IOError.as_neg_i32());
            }
            collect_index_node(fs, &child, external_node_cap(fs), ch.eh_depth, deferred)?;
        }
        deferred.push(child_blk);
    }
    Ok(())
}

/// Free every index/leaf METADATA block of the tree (not the data
/// extents). `freed_sectors` accumulates their 512-byte sectors.
pub fn ext4_ext_free_index_blocks(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &[u32; 15],
    freed_sectors: &mut u64,
) -> Result<(), i32> {
    let _tree = crate::fs::ext4::extent::TreeWrite::new();
    let root = i_block_bytes(i_block);
    let h = node_header(root);
    if h.eh_magic != EXT4_EXT_MAGIC || h.eh_depth == 0 {
        return Ok(());
    }
    let allocator = crate::fs::ext4::allocator::BlockAllocator::new(fs);
    free_index_node(fs, root, ROOT_NODE_CAP, h.eh_depth, &allocator, freed_sectors)
}

fn free_index_node(
    fs: &crate::fs::ext4::Ext4FileSystem,
    data: &[u8],
    cap: usize,
    depth: u16,
    allocator: &crate::fs::ext4::allocator::BlockAllocator,
    freed_sectors: &mut u64,
) -> Result<(), i32> {
    let h = node_header(data);
    let n = h.eh_entries as usize;
    if n > cap {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    for idx in node_indices(data, n) {
        let child_blk = idx.leaf_block();
        if depth >= 2 {
            let child = read_node(fs, child_blk)?;
            let ch = node_header(&child);
            if ch.eh_magic != EXT4_EXT_MAGIC {
                return Err(errno::Errno::IOError.as_neg_i32());
            }
            free_index_node(fs, &child, external_node_cap(fs), ch.eh_depth, allocator, freed_sectors)?;
        }
        allocator.free_block(child_blk)?;
        *freed_sectors += (fs.block_size / 512) as u64;
    }
    Ok(())
}

/// Rebuild the whole tree from `exts` (must be sorted by ee_block):
/// frees the old metadata blocks, resets the root, and appends each extent.
/// Returns the metadata sector delta (added - freed) for i_blocks.
pub fn ext4_ext_rebuild(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &mut [u32; 15],
    exts: &[RawExtent],
    csum_seed: u32,
) -> Result<i64, i32> {
    let _tree = crate::fs::ext4::extent::TreeWrite::new();
    let mut freed: u64 = 0;
    ext4_ext_free_index_blocks(fs, i_block, &mut freed)?;
    init_node_header(
        // SAFETY: i_block is 60 bytes; header write is in-bounds.
        i_block_bytes_mut(i_block),
        0,
        ROOT_NODE_CAP as u16,
    );
    let mut added: u64 = 0;
    for e in exts {
        ext4_ext_append(fs, i_block, e, &mut added, csum_seed)?;
    }
    Ok(added as i64 - freed as i64)
}

/// R108 (fi-fix-verify, crash-ordering): deferred-meta twin of
/// ext4_ext_rebuild for the truncate/punch paths. The OLD tree's
/// metadata blocks are COLLECTED into `deferred_meta` instead of freed:
/// clearing their bitmap bits while the on-disk root still points at the
/// old tree is the same re-free poison window as the data-block free
/// (crash → stale root walks reallocated tree blocks → garbage map →
/// re-free of live blocks). The caller frees the collected blocks only
/// after the rebuilt root is durably published (write_inode +
/// sync_inode_table_block). The `freed` accounting keeps counting them —
/// if the caller's drain is skipped (sync failure), i_blocks merely
/// undercounts a leaked tree (advisory field, benign).
pub fn ext4_ext_rebuild_deferred(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &mut [u32; 15],
    exts: &[RawExtent],
    deferred_meta: &mut alloc::vec::Vec<u64>,
    csum_seed: u32,
) -> Result<i64, i32> {
    let _tree = crate::fs::ext4::extent::TreeWrite::new();
    let mut freed: u64 = 0;
    ext4_ext_collect_index_blocks(fs, i_block, deferred_meta)?;
    // Count the deferred blocks as freed for the i_blocks delta (the
    // caller drains them right after the root goes durable).
    freed = deferred_meta.len() as u64 * (fs.block_size / 512) as u64;
    init_node_header(
        // SAFETY: i_block is 60 bytes; header write is in-bounds.
        i_block_bytes_mut(i_block),
        0,
        ROOT_NODE_CAP as u16,
    );
    let mut added: u64 = 0;
    for e in exts {
        ext4_ext_append(fs, i_block, e, &mut added, csum_seed)?;
    }
    Ok(added as i64 - freed as i64)
}

/// Descend to the leaf node whose key range covers `logical_block`.
/// Returns the leaf block number (0 when the tree has no covering child).
/// SAFETY: i_block is 60 bytes.
fn find_covering_leaf_blk(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &[u32; 15],
    logical_block: u64,
) -> Result<u64, i32> {
    let root = i_block_bytes(i_block);
    let h = node_header(root);
    if h.eh_magic != EXT4_EXT_MAGIC || h.eh_depth == 0 {
        return Ok(0);
    }
    let n = h.eh_entries as usize;
    if n > ROOT_NODE_CAP {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    if n == 0 {
        // Empty index root (corrupt/stale tree): the fallback below would
        // index idxs[0] of an empty slice and PANIC — report no leaf
        // instead (the caller treats 0 as a hole).
        return Ok(0);
    }
    // SAFETY: root holds up to ROOT_NODE_CAP index entries.
    let idxs =  node_indices(root, n) ;
    let mut child = 0u64;
    for idx in idxs {
        if logical_block >= idx.ei_block as u64 {
            child = idx.leaf_block();
        } else {
            break;
        }
    }
    if child == 0 {
        // Left of the first key — use the first leaf.
        child = idxs[0].leaf_block();
    }
    // Descend intermediate index nodes.
    let mut depth = h.eh_depth;
    while depth > 1 {
        // SAFETY: child is a valid fs block read from an index node.
        let data =  read_node(fs, child)? ;
        let ch = node_header(&data);
        if ch.eh_magic != EXT4_EXT_MAGIC || ch.eh_depth != depth - 1 {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        let cn = ch.eh_entries as usize;
        if cn > external_node_cap(fs) {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        // SAFETY: cn bounded by capacity.
        let cidxs =  node_indices(&data, cn) ;
        let mut next = cidxs[0].leaf_block();
        for idx in cidxs {
            if logical_block >= idx.ei_block as u64 {
                next = idx.leaf_block();
            } else {
                break;
            }
        }
        child = next;
        depth -= 1;
    }
    Ok(child)
}

/// Push `e` onto `out`, merging with the previous entry when the two are
/// logically+physically contiguous with the SAME unwritten state (the
/// append_node merge rule; u15 headroom per EXT4-MERGE).
#[inline]
fn push_merge(out: &mut alloc::vec::Vec<RawExtent>, e: RawExtent) {
    if let Some(l) = out.last_mut() {
        if l.unwritten == e.unwritten
            && l.end() == e.ee_block as u64
            && l.phys + l.len as u64 == e.phys
            && l.len as u64 + e.len as u64 <= 0x7FFE
        {
            l.len += e.len;
            return;
        }
    }
    out.push(e);
}

/// Splice a WRITTEN conversion of the logical range `[start, start+len)`
/// through a flat sorted extent list, merging neighbors. Returns None when
/// no unwritten extent overlapped the range (a no-op call). Takes an
/// iterator so no-op calls (the per-write common case on already-written
/// ranges) allocate nothing.
fn splice_converted<I: Iterator<Item = RawExtent>>(
    entries: I,
    start: u64,
    len: u64,
) -> Option<alloc::vec::Vec<RawExtent>> {
    let end = start.saturating_add(len);
    let mut out: alloc::vec::Vec<RawExtent> = alloc::vec::Vec::new();
    let mut changed = false;
    for e in entries {
        let e_end = e.end();
        if !e.unwritten || e_end <= start || e.ee_block as u64 >= end {
            push_merge(&mut out, e);
            continue;
        }
        changed = true;
        // Overlap [ov_s, ov_e) turns WRITTEN; unwritten prefix/suffix
        // survive around it.
        let ov_s = start.max(e.ee_block as u64);
        let ov_e = end.min(e_end);
        let e_start = e.ee_block as u64;
        if ov_s > e_start {
            push_merge(
                &mut out,
                RawExtent {
                    ee_block: e.ee_block,
                    phys: e.phys,
                    len: (ov_s - e_start) as u16,
                    unwritten: true,
                },
            );
        }
        push_merge(
            &mut out,
            RawExtent {
                ee_block: ov_s as u32,
                phys: e.phys + (ov_s - e_start),
                len: (ov_e - ov_s) as u16,
                unwritten: false,
            },
        );
        if ov_e < e_end {
            push_merge(
                &mut out,
                RawExtent {
                    ee_block: ov_e as u32,
                    phys: e.phys + (ov_e - e_start),
                    len: (e_end - ov_e) as u16,
                    unwritten: true,
                },
            );
        }
    }
    if changed {
        Some(out)
    } else {
        None
    }
}

/// Bulk unwritten->written conversion for a logical block range (the
/// reference kernel's write shape: Linux submits the write's bios over
/// unwritten extents directly and converts the extent STATE in bulk —
/// ext4_ext_convert_unwritten — one tree edit per write, never per block).
///
/// The range's covered unwritten extents are spliced into (unwritten
/// prefix, WRITTEN overlap, unwritten suffix) with neighbor merging in the
/// covering node; the common single-extent case is a node-local edit
/// (inline root: no tree I/O at all — the root lives in the inode; external
/// leaf: one checksummed write_node). Ranges crossing node boundaries or
/// overflowing a node's capacity fall back to gather/splice/rebuild. A
/// no-op call (nothing unwritten overlapping) costs only the covering
/// node's scan — no I/O, no edit.
///
/// Crash ordering note: the conversion happens BEFORE the data blocks are
/// written, exactly like the per-block materialize path it replaces (a
/// crash between the two exposes the preallocated block's stale bytes
/// instead of zeros — the documented NJ write-back stance; e2fsck's
/// unwritten-vs-bitmap pass covers it the same way it covers
/// ext4_ext_materialize_block).
///
/// `meta_delta` accumulates the SIGNED 512-byte-sector delta of tree
/// metadata (a rebuild may free more than it adds) — same contract as
/// ext4_ext_materialize_block.
pub fn ext4_ext_convert_unwritten(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &mut [u32; 15],
    start: u64,
    len: u64,
    meta_delta: &mut i64,
    csum_seed: u32,
) -> Result<(), i32> {
    let _tree = crate::fs::ext4::extent::TreeWrite::new();
    if len == 0 {
        return Ok(());
    }
    let end = start.saturating_add(len);
    let root = i_block_bytes(i_block);
    let rh = node_header(root);
    if rh.eh_magic != EXT4_EXT_MAGIC {
        return Ok(());
    }
    if rh.eh_depth == 0 {
        let n = rh.eh_entries as usize;
        if n > ROOT_NODE_CAP {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        // SAFETY: n bounded by ROOT_NODE_CAP (root 60-byte contract).
        let entries: &[Ext4Extent] =  node_extents(root, n) ;
        let Some(spliced) =
            splice_converted(entries.iter().map(|e| RawExtent::from_disk(e)), start, len)
        else {
            return Ok(());
        };
        if spliced.len() > ROOT_NODE_CAP {
            // Root cannot hold the splice (fragmented legacy tree): full
            // rebuild from the merged flat list.
            let delta = ext4_ext_rebuild(fs, i_block, &spliced, csum_seed)?;
            *meta_delta += delta;
            return Ok(());
        }
        // Node-local root splice.
        let mut node = root.to_vec();
        let h = node_header_mut(&mut node);
        h.eh_entries = spliced.len() as u16;
        // spliced.len() <= ROOT_NODE_CAP fits the 60-byte root.
        node_extents_mut(&mut node, ROOT_NODE_CAP)[..spliced.len()]
            .copy_from_slice(&spliced.iter().map(|e| e.to_disk()).collect::<alloc::vec::Vec<_>>());
        crate::fs::edges::kcopy(i_block.as_mut_ptr() as *mut u8, 0, node.as_ptr(), 0, 60);
        return Ok(());
    }
    // Depth >= 1: LEAF-LOCAL splices. The write's range usually covers a
    // handful of leaves; each covering leaf is read once, spliced under
    // its own capacity and written back with one checksum. The whole-tree
    // gather/splice/rebuild runs only when a leaf overflows (fragmented
    // legacy tree) — a per-write GATHER here was O(total-entries) on the
    // random-overwrite fsync row (mid-run ~2k entries → 80 us per 4 KiB
    // flushed page; the no-op path below is one cached leaf read + scan).
    let mut lb = start;
    let mut overflow = false;
    while lb < end {
        // SAFETY: i_block is the inode's extent root (60 bytes).
        let leaf_blk = find_covering_leaf_blk(fs, i_block, lb)?;
        if leaf_blk == 0 {
            // Left of the first leaf's key — no coverage, no unwritten.
            break;
        }
        // SAFETY: leaf_blk from the tree index walk.
        let mut node =  read_node(fs, leaf_blk)? ;
        let cap = external_node_cap(fs);
        let lh = node_header(&node);
        let n = lh.eh_entries as usize;
        if lh.eh_magic != EXT4_EXT_MAGIC || n > cap {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        // SAFETY: n bounded by cap.
        let entries: &[Ext4Extent] =  node_extents(&node, n) ;
        let leaf_end = entries
            .last()
            .map(|e| RawExtent::from_disk(e).end())
            .unwrap_or(lb);
        if leaf_end <= lb {
            break; // degenerate/empty leaf
        }
        let range_end = end.min(leaf_end);
        match splice_converted(entries.iter().map(|e| RawExtent::from_disk(e)), lb, range_end - lb) {
            None => {
                // No unwritten overlap in this leaf — advance.
                lb = leaf_end;
            }
            Some(spliced) => {
                if spliced.len() > cap {
                    overflow = true;
                    break;
                }
                let h = node_header_mut(&mut node);
                h.eh_entries = spliced.len() as u16;
                // SAFETY: spliced.len() <= cap fits the node buffer.
                                    let disk: alloc::vec::Vec<_> =
                        spliced.iter().map(|e| e.to_disk()).collect();
                    node_extents_mut(&mut node, cap)[..spliced.len()].copy_from_slice(&disk);
                
                // SAFETY: leaf_blk from the tree walk.
                 write_node(fs, leaf_blk, &node, csum_seed)? ;
                lb = leaf_end;
            }
        }
    }
    if overflow {
        // A leaf cannot hold its splice: whole-tree rebuild from the
        // merged flat list (this also collapses a fragmented legacy
        // tree back toward the inline root).
        let all = ext4_ext_gather(fs, i_block)?;
        let Some(spliced) = splice_converted(all.into_iter(), start, len) else {
            return Ok(());
        };
        let delta = ext4_ext_rebuild(fs, i_block, &spliced, csum_seed)?;
        *meta_delta += delta;
    }
    Ok(())
}

/// Write-time conversion for unwritten extents (any tree depth): mark the
/// single logical block WRITTEN, splitting its extent into up to three
/// entries. The covering node (inline root OR external leaf) is spliced
/// in place when it has room; a FULL node falls back to a whole-tree
/// gather/splice/rebuild (the old inline-only path returned EIO for a
/// 4-entry root — writes into fragmented preallocations failed).
/// Returns the physical block. `meta_delta` accumulates the SIGNED
/// 512-byte-sector delta of tree metadata (a rebuild can FREE more than
/// it adds); the caller applies it to i_blocks with saturation.
pub fn ext4_ext_materialize_block(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &mut [u32; 15],
    logical_block: u64,
    meta_delta: &mut i64,
    csum_seed: u32,
) -> Result<Option<u64>, i32> {
    let _tree = crate::fs::ext4::extent::TreeWrite::new();
    // Resolve the covering node: the inline root (depth 0) or the
    // external leaf reached through the index walk.
    let root = i_block_bytes(i_block);
    let rh = node_header(root);
    if rh.eh_magic != EXT4_EXT_MAGIC {
        return Ok(None);
    }
    let (mut node, node_blk, cap): (alloc::vec::Vec<u8>, Option<u64>, usize) = if rh.eh_depth == 0 {
        (root.to_vec(), None, ROOT_NODE_CAP)
    } else {
        let blk = find_covering_leaf_blk(fs, i_block, logical_block)?;
        if blk == 0 {
            return Ok(None); // hole (left of the first leaf's key)
        }
        // SAFETY: blk comes from the tree index walk.
        ( read_node(fs, blk)? , Some(blk), external_node_cap(fs))
    };
    let lh = node_header(&node);
    let n = lh.eh_entries as usize;
    if lh.eh_magic != EXT4_EXT_MAGIC || n > cap {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    // SAFETY: n bounded by cap per the node contract.
    let entries =  node_extents(&node, n) .to_vec();
    let mut hit: Option<usize> = None;
    for (i, e) in entries.iter().enumerate() {
        let start = e.ee_block as u64;
        let end = start + e.length() as u64;
        if logical_block >= start && logical_block < end {
            if !e.is_unwritten() {
                return Ok(Some(e.start_block() + (logical_block - start)));
            }
            hit = Some(i);
            break;
        }
    }
    let Some(idx) = hit else {
        return Ok(None); // hole in this leaf
    };
    let raw = RawExtent::from_disk(&entries[idx]);
    let prefix = (logical_block - raw.ee_block as u64) as u16;
    let suffix = raw.len - prefix - 1;

    let mut pieces: alloc::vec::Vec<Ext4Extent> = alloc::vec::Vec::new();
    if prefix > 0 {
        pieces.push(RawExtent { ee_block: raw.ee_block, phys: raw.phys, len: prefix, unwritten: true }.to_disk());
    }
    pieces.push(RawExtent { ee_block: raw.ee_block + prefix as u32, phys: raw.phys + prefix as u64, len: 1, unwritten: false }.to_disk());
    if suffix > 0 {
        pieces.push(RawExtent { ee_block: raw.ee_block + prefix as u32 + 1, phys: raw.phys + prefix as u64 + 1, len: suffix, unwritten: true }.to_disk());
    }

    if n + pieces.len() - 1 <= cap {
        // Node-local splice.
        let mut new_entries: alloc::vec::Vec<Ext4Extent> = alloc::vec::Vec::with_capacity(n + 2);
        new_entries.extend_from_slice(&entries[..idx]);
        new_entries.extend_from_slice(&pieces);
        new_entries.extend_from_slice(&entries[idx + 1..]);
        let h = node_header_mut(&mut node);
        h.eh_entries = new_entries.len() as u16;
        // SAFETY: new_entries.len() <= cap fits the node buffer.
         node_extents_mut(&mut node, cap)[..new_entries.len()].copy_from_slice(&new_entries) ;
        match node_blk {
            Some(blk) => {
                // SAFETY: blk from the tree walk.
                 write_node(fs, blk, &node, csum_seed)? ;
            }
            None => {
                // Root: copy the 60-byte image back.
                // same-size copy into i_block.
                crate::fs::edges::kcopy(i_block.as_mut_ptr() as *mut u8, 0, node.as_ptr(), 0, 60);
            }
        }
        Ok(Some(raw.phys + prefix as u64))
    } else {
        // Node full: whole-tree rebuild with the split applied.
        let mut all = ext4_ext_gather(fs, i_block)?;
        let mut spliced = false;
        for (i, e) in all.iter().enumerate() {
            if e.ee_block == raw.ee_block && e.phys == raw.phys && e.len == raw.len {
                let mut repl: alloc::vec::Vec<RawExtent> = alloc::vec::Vec::new();
                if prefix > 0 {
                    repl.push(RawExtent { ee_block: raw.ee_block, phys: raw.phys, len: prefix, unwritten: true });
                }
                repl.push(RawExtent { ee_block: raw.ee_block + prefix as u32, phys: raw.phys + prefix as u64, len: 1, unwritten: false });
                if suffix > 0 {
                    repl.push(RawExtent { ee_block: raw.ee_block + prefix as u32 + 1, phys: raw.phys + prefix as u64 + 1, len: suffix, unwritten: true });
                }
                all.splice(i..i + 1, repl);
                spliced = true;
                break;
            }
        }
        if !spliced {
            return Err(errno::Errno::IOError.as_neg_i32());
        }
        let delta = ext4_ext_rebuild(fs, i_block, &all, csum_seed)?;
        // SIGNED accumulation: a shrinking rebuild has delta < 0. The
        // old u64 form folded a negative delta into ~u64::MAX and the
        // caller's `i_blocks += hm` then overflow-panicked the kernel
        // (dio_read on a fragmented ext4: "attempt to add with
        // overflow" at ext4/file.rs).
        *meta_delta += delta;
        Ok(Some(raw.phys + prefix as u64))
    }
}

/// The index entries that lead from `node` down to the entry that points
/// at `leaf`, this node's entry first: (the node's block, 0 for the root;
/// the entry's position). Only index nodes are visited. False when no
/// entry of the subtree points at `leaf`.
fn index_path_to(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &[u32; 15],
    node: u64,
    leaf: u64,
    path: &mut alloc::vec::Vec<(u64, usize)>,
) -> Result<bool, i32> {
    let data = if node == 0 {
        i_block_bytes(i_block).to_vec()
    } else {
        read_node(fs, node)?
    };
    let h = node_header(&data);
    if h.eh_magic != EXT4_EXT_MAGIC || h.eh_depth == 0 {
        return Ok(false);
    }
    let cap = if node == 0 {
        ROOT_NODE_CAP
    } else {
        external_node_cap(fs)
    };
    let n = h.eh_entries as usize;
    if n > cap {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    let idxs = node_indices(&data, n);
    if h.eh_depth == 1 {
        if let Some(pos) = idxs.iter().position(|ix| ix.leaf_block() == leaf) {
            path.push((node, pos));
            return Ok(true);
        }
        return Ok(false);
    }
    for (pos, ix) in idxs.iter().enumerate() {
        path.push((node, pos));
        if index_path_to(fs, i_block, ix.leaf_block(), leaf, path)? {
            return Ok(true);
        }
        path.pop();
    }
    Ok(false)
}

/// ext4_ext_correct_indexes: `leaf` got a new FIRST extent, `border` is
/// its block. The index entry that points at the leaf takes that block
/// as its key, and so does the entry above it while each corrected entry
/// is its node's first: the key of a leftmost child is the smallest block
/// its subtree maps, and a lookup of a block left of every key is a hole.
///
/// Until 2026-12-19 the key stayed where it was. A write into a hole left
/// of a leaf's first extent went to that leaf's first slot
/// (find_covering_leaf_blk hands a block left of the first key to the
/// first leaf), the key above did not move, and no lookup found the
/// extent again: the block kept the bytes and the file read a hole. It
/// only showed once the page left the cache, so only under memory
/// pressure (LTP ftest01, ftest05 and ftest07 in the full list after
/// fork13 had leaked every kernel stack: every page a child wrote was
/// flushed and evicted at once, and the chunk read back as zeros;
/// `ftlike` with ftl_press=900, `exthole`).
///
/// `i_block` is the root; the other index nodes go through the block
/// cache like every external node.
fn ext4_ext_correct_indexes(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &mut [u32; 15],
    leaf: u64,
    border: u32,
    csum_seed: u32,
) -> Result<(), i32> {
    {
        let h = node_header(i_block_bytes(i_block));
        if h.eh_magic != EXT4_EXT_MAGIC || h.eh_depth == 0 {
            return Ok(());
        }
    }
    let mut path: alloc::vec::Vec<(u64, usize)> = alloc::vec::Vec::new();
    if !index_path_to(fs, i_block, 0, leaf, &mut path)? {
        return Ok(());
    }
    // Bottom-up like the reference: the leaf's parent entry always, the
    // next one up only while the entry below it is its node's first.
    let mut k = path.len() - 1;
    loop {
        let (blk, pos) = path[k];
        if blk == 0 {
            let n = node_header(i_block_bytes(i_block)).eh_entries as usize;
            if pos >= node_indices(i_block_bytes(i_block), n).len() {
                return Err(errno::Errno::IOError.as_neg_i32());
            }
            node_indices_mut(i_block_bytes_mut(i_block), n)[pos].ei_block = border;
        } else {
            let mut data = read_node(fs, blk)?;
            let n = node_header(&data).eh_entries as usize;
            if pos >= node_indices(&data, n).len() {
                return Err(errno::Errno::IOError.as_neg_i32());
            }
            node_indices_mut(&mut data, n)[pos].ei_block = border;
            write_node(fs, blk, &data, csum_seed)?;
        }
        if k == 0 || pos != 0 {
            return Ok(());
        }
        k -= 1;
    }
}

/// Insert a WRITTEN extent (any tree depth): inline root keeps the sorted
/// fast path; deep trees insert into the covering leaf (rebuild fallback).
/// `meta_delta` accumulates the SIGNED metadata-sector delta (see
/// ext4_ext_materialize_block).
pub fn ext4_ext_insert_written(
    fs: &crate::fs::ext4::Ext4FileSystem,
    i_block: &mut [u32; 15],
    ee_block: u64,
    phys: u64,
    len: u16,
    meta_delta: &mut i64,
    csum_seed: u32,
) -> Result<(), i32> {
    let _tree = crate::fs::ext4::extent::TreeWrite::new();
    {
        let root = i_block_bytes(i_block);
        let h = node_header(root);
        if h.eh_magic != EXT4_EXT_MAGIC {
            return Ok(());
        }
        if h.eh_depth == 0 {
            match insert_written_inline(i_block, ee_block, phys, len) {
                Ok(()) => return Ok(()),
                // Full inline root: fall through to the rebuild path
                // below (gather every extent, insert sorted, rebuild —
                // writing into a hole of a 4-fragment file used to
                // EIO here).
                Err(_) => {}
            }
            let mut all = ext4_ext_gather(fs, i_block)?;
            let pos = all
                .iter()
                .position(|e| e.ee_block as u64 > ee_block)
                .unwrap_or(all.len());
            all.insert(pos, RawExtent { ee_block: ee_block as u32, phys, len, unwritten: false });
            let delta = ext4_ext_rebuild(fs, i_block, &all, csum_seed)?;
            // SIGNED accumulation — see the rebuild-fallback note in
            // ext4_ext_materialize_block above.
            *meta_delta += delta;
            return Ok(());
        }
    }
    let leaf_blk = find_covering_leaf_blk(fs, i_block, ee_block)?;
    if leaf_blk == 0 {
        return insert_written_inline(i_block, ee_block, phys, len);
    }
    // SAFETY: leaf_blk from the tree walk.
    let mut leaf =  read_node(fs, leaf_blk)? ;
    let cap = external_node_cap(fs);
    let lh = node_header(&leaf);
    let n = lh.eh_entries as usize;
    if lh.eh_magic != EXT4_EXT_MAGIC || n > cap {
        return Err(errno::Errno::IOError.as_neg_i32());
    }
    // SAFETY: n bounded by cap.
    let entries =  node_extents(&leaf, n) .to_vec();
    // Merge with the last entry when contiguous. Guard like append_node
    // (review EXT4-MERGE): (a) the unwritten states must MATCH — merging a
    // written insert into a trailing UNWRITTEN extent cleared bit 15 of
    // ee_len, marking the whole never-materialized preallocation WRITTEN
    // (reads of it then served disk garbage instead of zeros; Linux's
    // ext4_can_extents_be_merged rejects mixed states); (b) the u15
    // headroom — `& 0x7FFF` on an overflowing sum silently truncated the
    // mapping instead of refusing the merge. Guard failed = separate entry
    // via the sorted insert below.
    if let Some(last) = entries.last() {
        let last_raw = RawExtent::from_disk(last);
        if !last_raw.unwritten
            && last_raw.len as u64 + len as u64 <= 0x7FFE
            && last_raw.end() == ee_block
            && last_raw.phys + last_raw.len as u64 == phys
        {
            let mut ne = entries.clone();
            let l = ne.last_mut().unwrap();
            l.ee_len = last_raw.len + len;
            let h = node_header_mut(&mut leaf);
            h.eh_entries = ne.len() as u16;
            // SAFETY: ne.len() <= cap.
             node_extents_mut(&mut leaf, cap)[..ne.len()].copy_from_slice(&ne) ;
            // SAFETY: leaf_blk valid.
             write_node(fs, leaf_blk, &leaf, csum_seed)? ;
            return Ok(());
        }
    }
    if n < cap {
        // Sorted insert into the leaf.
        let mut new_entries = entries.clone();
        let pos = new_entries
            .iter()
            .position(|e| e.ee_block as u64 > ee_block)
            .unwrap_or(new_entries.len());
        new_entries.insert(
            pos,
            RawExtent { ee_block: ee_block as u32, phys, len, unwritten: false }.to_disk(),
        );
        let h = node_header_mut(&mut leaf);
        h.eh_entries = new_entries.len() as u16;
        // SAFETY: new_entries.len() <= cap.
         node_extents_mut(&mut leaf, cap)[..new_entries.len()].copy_from_slice(&new_entries) ;
        // SAFETY: leaf_blk valid.
         write_node(fs, leaf_blk, &leaf, csum_seed)? ;
        if pos == 0 {
            // The extent is the leaf's first now: the key of the entry
            // that points at the leaf comes down to it.
            ext4_ext_correct_indexes(fs, i_block, leaf_blk, ee_block as u32, csum_seed)?;
        }
        Ok(())
    } else {
        // Leaf full: whole-tree rebuild with the entry inserted sorted.
        let mut all = ext4_ext_gather(fs, i_block)?;
        let pos = all
            .iter()
            .position(|e| e.ee_block as u64 > ee_block)
            .unwrap_or(all.len());
        all.insert(pos, RawExtent { ee_block: ee_block as u32, phys, len, unwritten: false });
        let delta = ext4_ext_rebuild(fs, i_block, &all, csum_seed)?;
        // SIGNED accumulation — see the rebuild-fallback note in
        // ext4_ext_materialize_block above.
        *meta_delta += delta;
        Ok(())
    }
}
