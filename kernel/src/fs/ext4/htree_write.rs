//! ext4 htree write side — directory-index INSERT support.
//!
//! Reference: fs/ext4/namei.c (make_indexed_dir, ext4_dx_add_entry,
//! do_split, dx_insert_block, dx_move_dirents, dx_pack_dirents) with the
//! namei.h on-disk layout, verified verbatim against the fetched source:
//!
//! ```text
//! struct fake_dirent { le32 inode; le16 rec_len; u8 name_len; u8 file_type; }   // 8 B
//! struct dx_countlimit { le16 limit; le16 count; }  // overlays entries[0].hash:
//!                                                   // limit = LOW u16, count = HIGH u16
//! struct dx_entry { le32 hash; le32 block; }        // 8 B
//! struct dx_root {
//!     fake_dirent dot;       //  0..8  (".", rec_len 12)
//!     char dot_name[4];      //  8..12
//!     fake_dirent dotdot;    // 12..20 (rec_len = blocksize-12: the ".." dirent
//!     char dotdot_name[4];   // 20..24  spans the index area so a LINEAR walk
//!                            //          of block 0 stops after "..")
//!     dx_root_info info;     // 24..32 {le32 reserved_zero; u8 hash_version;
//!                            //          u8 info_length=8; u8 indirect_levels;
//!                            //          u8 unused_flags}
//!     dx_entry entries[];    // 32..    entry[0] = sentinel {countlimit, leaf}
//! }
//! struct dx_node { fake_dirent fake; dx_entry entries[]; }   // entries at 8
//! ```
//!
//! dx_root_limit = (blocksize - 12 - 12 - 8) / 8 (508 at 4 KiB);
//! dx_node_limit = (blocksize - 8) / 8 (511 at 4 KiB) — matches the read
//! side's parse_index_block formulas bit-for-bit.
//!
//! Scope (honest divergences, all reference-compatible for the images we
//! target):
//! - metadata_csum filesystems never mount (KNOWN_RO_COMPAT refuses), so
//!   the dx_tail checksum machinery is not ported; every entry point
//!   still gates on !fs.metadata_csum.
//! - Index growth to a second level (dx_grow) requires the large_dir
//!   feature, which these images lack; the reference itself returns
//!   ENOSPC at the max htree level without it. A full root (508 leaves ≈
//!   43k+ entries post-split) takes the same ENOSPC. Insertion into an
//!   EXTERNAL image's indirect_levels>=1 directory returns ENOSPC (no
//!   interior-node splits); deletion and lookup descend those trees
//!   normally.
//! - Conversion (make_indexed_dir) writes leaf → root → inode-flag in
//!   that order; a crash in the one-block window between root and flag
//!   leaves a dir whose block 0 is dx-shaped while the flag still says
//!   linear (its ".." rec_len hides the moved entries from a linear
//!   walk). This is the same eager-write crash-window class as the rest
//!   of the write-through path; the true-journaling round closes it.
//!
//! Block discipline: everything runs under namei::ENTRY_MUTEX (taken by
//! the ext4_add_entry / ext4_delete_entry wrappers), buffers are Vec
//! clones edited in place and written through write_entry_block_ordered
//! (the linear path's ordered-publication contract).

use super::features;
use super::inode::Ext4InodeOnDisk;
use super::namei::{
    add_block_to_inode, add_entry_to_block, dir_block_seal, find_entry_space, get_dir_block_nr,
    read_block_to_vec, write_entry_block_ordered,
};
use super::Ext4FileSystem;

/// Read-only view over a pinned block (reference discipline: dx_probe
/// reads the index blocks in the page cache and edits nothing — the
/// mutations happen through separate owned buffers at write time). The
/// closure keeps the borrow contained; brelse runs on every return.
fn with_block_data<T>(
    fs: &Ext4FileSystem,
    blocknr: u64,
    f: impl FnOnce(&[u8]) -> T,
) -> Result<T, i32> {
    let bh = super::bio::bread(fs.device, blocknr)
        .ok_or(crate::errno::Errno::IOError.as_neg_i32())?;
    // SAFETY: bh is pinned by bread; the closure reads block_size bytes
    // of b_data through the verified edge (same contract as every
    // read-only bh_data site in namei.rs).
    let r = f(crate::fs::bio::bh_data(&bh));
    super::bio::brelse(bh);
    Ok(r)
}

/// The reference's ERR_BAD_DX_DIR sentinel (namei.c): "the index is
/// corrupt/unusable — fall back to linear". Kept as a private errno so
/// callers can distinguish index corruption from real I/O errors (the
/// reference's dx_fallback contract).
pub(crate) const ERR_BAD_DX_DIR: i32 = -75000;

#[inline]
fn eio() -> i32 {
    crate::errno::Errno::IOError.as_neg_i32()
}

#[inline]
fn enospc() -> i32 {
    crate::errno::Errno::NoSpaceLeftOnDevice.as_neg_i32()
}

/// s_feature_compat bit 0x2: directory index is a compatible feature the
/// on-disk format expects writers to maintain when they set EXT4_INDEX_FL.
pub(crate) fn sb_has_dir_index(fs: &Ext4FileSystem) -> bool {
    fs.dir_index
}

/// The mount-parsed s_def_hash_version: the hash version new dx roots
/// carry (reference make_indexed_dir: EXT4_SB->s_def_hash_version).
/// Fallback 1 = half_md4 (mke2fs's default).
fn default_hash_version(fs: &Ext4FileSystem) -> u8 {
    let v = fs.def_hash_version;
    if v == 0 || v == 1 || v == 2 {
        v
    } else {
        1
    }
}

#[inline]
fn dx_root_limit(block_size: usize) -> usize {
    (block_size - 12 - 12 - 8) / 8
}

#[inline]
fn dx_node_limit(block_size: usize) -> usize {
    (block_size - 8) / 8
}

#[inline]
fn get_count(data: &[u8], entries_off: usize) -> usize {
    u16::from_le_bytes(data[entries_off + 2..entries_off + 4].try_into().unwrap_or([0; 2])) as usize
}

#[inline]
fn get_limit(data: &[u8], entries_off: usize) -> usize {
    u16::from_le_bytes(data[entries_off..entries_off + 2].try_into().unwrap_or([0; 2])) as usize
}

#[inline]
fn set_countlimit(data: &mut [u8], entries_off: usize, limit: usize, count: usize) {
    // dx_countlimit overlays entry[0].hash: limit = le16 at +0, count = le16 at +2.
    data[entries_off..entries_off + 2].copy_from_slice(&(limit as u16).to_le_bytes());
    data[entries_off + 2..entries_off + 4].copy_from_slice(&(count as u16).to_le_bytes());
}

#[inline]
fn entry_hash(data: &[u8], entries_off: usize, i: usize) -> u32 {
    let o = entries_off + i * 8;
    u32::from_le_bytes(data[o..o + 4].try_into().unwrap_or([0; 4]))
}

#[inline]
fn entry_block(data: &[u8], entries_off: usize, i: usize) -> u32 {
    let o = entries_off + i * 8 + 4;
    u32::from_le_bytes(data[o..o + 4].try_into().unwrap_or([0; 4])) & 0x0fff_ffff
}

#[inline]
fn set_entry_block(data: &mut [u8], entries_off: usize, i: usize, block: u32) {
    let o = entries_off + i * 8 + 4;
    data[o..o + 4].copy_from_slice(&block.to_le_bytes());
}

/// One frame of the write-side dx descent — pure metadata, no pinned
/// buffers (every block edit below works on a fresh Vec read).
struct WFrame {
    /// Logical dir block holding this index block (root = 0).
    logical: u64,
    entries_off: usize,
    count: usize,
    /// Selected entry index (binary-search result; 0 = the sentinel).
    at: usize,
}

/// dx_probe for the writer (reference dx_probe descent, metadata only).
/// Returns the lookup hash, the frame stack (root first; the LAST frame
/// is the leaf's parent — the one dx_insert_block edits), and the leaf's
/// logical block. None = corrupt index or unsupported hash version (the
/// caller's dx_fallback).
fn dx_probe_write(
    fs: &Ext4FileSystem,
    dir: &Ext4InodeOnDisk,
    name: &[u8],
) -> Option<(u32, alloc::vec::Vec<WFrame>, u32)> {
    let block_size = fs.block_size as usize;

    // ---- root (logical block 0) ---------------------------------------
    // In-place read (reference dx_probe reads the pinned bh): extract
    // the descent metadata, brelse, return pure values.
    let root_phys = match get_dir_block_nr(fs, dir, 0) {
        Ok(p) => p,
        Err(_) => return None,
    };
    let parsed = with_block_data(
        fs,
        root_phys,
        |d| -> Option<(u32, usize, usize, u32, usize, usize)> {
            if d.len() < block_size {
                return None;
            }
            // dx_probe's validation order: hash version, unused flags,
            // levels.
            let hash_version = d[28];
            let levels = d[30] as usize;
            if !(hash_version == 0 || hash_version == 1 || hash_version == 2) {
                return None;
            }
            if d[31] & 1 != 0 || levels > 1 {
                return None;
            }
            let rlen0 = u16::from_le_bytes(d[4..6].try_into().ok()?) as usize;
            if rlen0 != 12 {
                return None;
            }
            let rlen1 = u16::from_le_bytes(d[16..18].try_into().ok()?) as usize;
            if rlen1 != block_size - 12 {
                return None;
            }
            let reserved_zero = u32::from_le_bytes(d[24..28].try_into().ok()?);
            let info_length = d[29];
            if reserved_zero != 0 || info_length != 8 {
                return None;
            }
            let entries_off = 32usize;
            let count = get_count(d, entries_off);
            if get_limit(d, entries_off) != dx_root_limit(block_size) || count == 0 {
                return None;
            }
            let version = hash_version + if fs.hash_unsigned { 3 } else { 0 };
            let (hash, _minor) = super::htree::dirhash(name, version, &fs.hash_seed)?;
            let at = bisect(d, entries_off, count, hash);
            let child = entry_block(d, entries_off, at);
            Some((hash, levels, at, child, count, entries_off))
        },
    )
    .ok()?;
    let (hash, levels, at, mut child, count, entries_off) = parsed?;
    let mut frames = alloc::vec::Vec::with_capacity(levels + 1);
    frames.push(WFrame { logical: 0, entries_off, count, at });
    let mut frames = alloc::vec::Vec::with_capacity(levels + 1);
    frames.push(WFrame { logical: 0, entries_off, count, at });

    // ---- descend indirect levels (cycle-checked like the read probe) --
    let mut visited: alloc::vec::Vec<u32> = alloc::vec![u32::MAX; levels + 1];
    visited[0] = 0;
    for level in 0..levels {
        for i in 0..=level {
            if visited[i] == child {
                return None;
            }
        }
        visited[level + 1] = child;
        let node_logical = child;
        // In-place read (see the root read above).
        let parsed = with_block_data(
            fs,
            match get_dir_block_nr(fs, dir, node_logical as u64) {
                Ok(p) => p,
                Err(_) => return None,
            },
            |nd| -> Option<(usize, usize, u32)> {
                if nd.len() < block_size {
                    return None;
                }
                // dx_node: fake dirent rec_len == blocksize, countlimit at 8.
                let rlen = u16::from_le_bytes(nd[4..6].try_into().ok()?) as usize;
                if rlen != block_size {
                    return None;
                }
                let eoff = 8usize;
                let ncount = get_count(nd, eoff);
                if get_limit(nd, eoff) != dx_node_limit(block_size) || ncount == 0 {
                    return None;
                }
                let nat = bisect(nd, eoff, ncount, hash);
                Some((eoff, ncount, entry_block(nd, eoff, nat)))
            },
        )
        .ok()?;
        let Some((eoff, ncount, nat)) = parsed else {
            return None;
        };
        child = nat;
        frames.push(WFrame {
            logical: node_logical as u64,
            entries_off: eoff,
            count: ncount,
            at: nat as usize,
        });
    }
    // `child` now names the leaf; frames.last() is its parent index block.
    Some((hash, frames, child))
}

#[inline]
fn bisect(data: &[u8], entries_off: usize, count: usize, hash: u32) -> usize {
    let mut p: isize = 1;
    let mut q: isize = count as isize - 1;
    while p <= q {
        let m = (p + q) / 2;
        if entry_hash(data, entries_off, m as usize) > hash {
            q = m - 1;
        } else {
            p = m + 1;
        }
    }
    (p - 1) as usize
}

/// dx_insert_block (reference dx_insert_block): splice {hash, block} into
/// the parent frame's entries at `at + 1`, bumping the countlimit count.
/// Caller must have checked count < limit.
fn dx_insert_block(parent: &mut [u8], entries_off: usize, at: usize, hash: u32, block: u32) {
    let count = get_count(parent, entries_off);
    let src = entries_off + (at + 1) * 8;
    let len = (count - at - 1) * 8;
    parent.copy_within(src..src + len, src + 8);
    let o = entries_off + (at + 1) * 8;
    parent[o..o + 4].copy_from_slice(&hash.to_le_bytes());
    set_entry_block(parent, entries_off, at + 1, block);
    let c = (count as u16 + 1).to_le_bytes();
    parent[entries_off + 2..entries_off + 4].copy_from_slice(&c);
}

/// Append a fresh block to the directory and return (physical, logical).
/// The linear path's append sequence: allocate, WRITE the content, then
/// attach to the inode (i_size += blocksize) — the ordered contract keeps
/// the allocation bitmap ahead of the naming entry.
fn append_dir_block_phys(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    dir: &mut Ext4InodeOnDisk,
    content: &[u8],
) -> Result<(u64, u64), i32> {
    let block_size = fs.block_size as usize;
    let logical = (dir.i_size as usize + block_size - 1) / block_size;
    let allocator = super::allocator::BlockAllocator::new(fs);
    let goal_group = (dir_ino / fs.inodes_per_group).min(fs.group_count - 1);
    let phys = allocator.alloc_block(goal_group)?;
    write_entry_block_ordered(fs, phys, content)?;
    add_block_to_inode(fs, dir_ino, dir, phys)?;
    Ok((phys, logical as u64))
}

/// ext4_dx_add_entry (reference flow): probe to the leaf, insert; on a
/// full leaf split it (do_split) and splice the new half into the parent
/// index. Returns ERR_BAD_DX_DIR when the index is unusable (caller
/// clears EXT4_INDEX_FL and falls back to linear — the dx_fallback
/// contract); ENOSPC at the documented level limits.
pub(crate) fn ext4_dx_add_entry(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    dir: &mut Ext4InodeOnDisk,
    name: &[u8],
    new_ino: u32,
    file_type: u8,
) -> Result<(), i32> {
    if fs.metadata_csum {
        return Err(ERR_BAD_DX_DIR);
    }
    let block_size = fs.block_size as usize;

    // The reference re-probes ("again:") after index-structure changes;
    // this port changes structure only through make_indexed_dir (reached
    // from the linear path), so a single pass matches it here.
    let (hash, frames, leaf_logical) = dx_probe_write(fs, dir, name).ok_or(ERR_BAD_DX_DIR)?;

    // Interior index blocks exist only in external images (we never
    // create levels >= 1); interior-node splits are not ported — the
    // reference's own non-large_dir limit is ENOSPC. NOT the fallback
    // errno: the tree is fine, it just cannot take another split.
    if frames.len() > 1 {
        return Err(enospc());
    }
    let root = &frames[0];

    // Plain insert first (reference add_dirent_to_buf; ENOSPC drives the
    // split path). In place: pin the leaf bh, edit through bh_data_mut,
    // journal-register, and let sync_dirty_buffer defer under the
    // handle — the linear path's dir-block discipline (namei.rs). The
    // reference edits the pinned bh the same way (add_dirent_to_buf);
    // the clone path this replaces paid a 4 K alloc+memcpy per insert
    // on top of the full-block copy-back.
    let leaf_phys = get_dir_block_nr(fs, dir, leaf_logical as u64)?;
    // SAFETY: bh is pinned by bread for the whole edit window; the
    // bh_data_mut edit and the journal register run inside it, brelse
    // at every exit (linear-path dir-block discipline).
    let bh = super::bio::bread(fs.device, leaf_phys).ok_or_else(eio)?;
    let mut inserted = false;
    {
        let data = crate::fs::edges::bh_data_mut(bh);
        if let Some(offset) = find_entry_space(data, name.len(), block_size, 0) {
            if add_entry_to_block(data, offset, name, new_ino, file_type, block_size, 0).is_ok() {
                dir_block_seal(fs, dir_ino, data);
                super::bio::bh_set_state_bit(&bh, super::bio::BufferState::BH_Dirty);
                if let Some(handle) = crate::fs::edges::current_jbd2_handle() {
                    let _ = crate::fs::edges::jbd2_dirty_metadata(handle, bh);
                }
                inserted = true;
            }
        }
    }
    if inserted {
        let sync_res = super::bio::sync_dirty_buffer(bh);
        super::bio::brelse(bh);
        sync_res?;
        return Ok(());
    }
    super::bio::brelse(bh);

    // Leaf full. Split the index first only if the root is full
    // (reference "Need to split index?"); a full root without large_dir
    // is ENOSPC — same answer the reference gives at its max level.
    {
        let root_vec =
            read_block_to_vec(fs.device, get_dir_block_nr(fs, dir, root.logical)?, block_size)?;
        if get_count(&root_vec, root.entries_off) == get_limit(&root_vec, root.entries_off) {
            return Err(enospc());
        }
    }

    // do_split: halve the leaf, splice the new half into the root, then
    // insert the entry into whichever half owns its hash.
    // Split path: re-read the leaf as an owned buffer (the compaction
    // rebuilds both halves; the clone is the working set, not a hot-path
    // cost — splits happen once per half-full leaf).
    let leaf = read_block_to_vec(fs.device, leaf_phys, block_size)?;
    let target_phys = do_split(
        fs, dir_ino, dir, hash, root.at, root.entries_off, leaf_logical as u64, leaf,
    )?;
    let mut target = read_block_to_vec(fs.device, target_phys, block_size)?;
    if find_entry_space(&target, name.len(), block_size, 0).is_none() {
        // The split leaves both halves at most half full — unreachable on
        // a well-formed block; refuse rather than corrupt.
        return Err(enospc());
    }
    insert_into_leaf(fs, dir_ino, &mut target, target_phys, name, new_ino, file_type)
}

/// add_dirent_to_buf equivalent on a Vec leaf: space is known to exist.
fn insert_into_leaf(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    leaf: &mut alloc::vec::Vec<u8>,
    leaf_phys: u64,
    name: &[u8],
    new_ino: u32,
    file_type: u8,
) -> Result<(), i32> {
    let block_size = fs.block_size as usize;
    let offset =
        find_entry_space(leaf, name.len(), block_size, 0).ok_or_else(enospc)?;
    add_entry_to_block(leaf, offset, name, new_ino, file_type, block_size, 0)?;
    dir_block_seal(fs, dir_ino, leaf);
    write_entry_block_ordered(fs, leaf_phys, leaf)
}

/// do_split (reference shape): halve a full leaf by hash order, move the
/// upper half into a fresh appended block, splice that block into the
/// parent index frame, and return the PHYSICAL block of the half that
/// owns the pending entry's hash (where the caller inserts it).
#[allow(clippy::too_many_arguments)]
fn do_split(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    dir: &mut Ext4InodeOnDisk,
    hash: u32,
    root_at: usize,
    root_entries_off: usize,
    leaf_logical: u64,
    mut leaf: alloc::vec::Vec<u8>,
) -> Result<u64, i32> {
    let block_size = fs.block_size as usize;

    // dx_make_map + dx_sort_map: live entries → (hash, offs, size), hash
    // order (stable sort — the reference's bubble sort keeps disk order
    // on ties).
    let mut map: alloc::vec::Vec<(u32, usize, usize)> = alloc::vec::Vec::new(); // (hash, offs, size)
    {
        // Hash version lives in the root's info block; every entry hashes
        // with the SAME version/seed the lookup used (dx_make_map threads
        // the caller's hinfo).
        let root_vec =
            read_block_to_vec(fs.device, get_dir_block_nr(fs, dir, 0)?, block_size)?;
        let hash_version = root_vec[28];
        let version = hash_version + if fs.hash_unsigned { 3 } else { 0 };
        drop(root_vec);
        let mut off = 0usize;
        while off + 8 <= block_size {
            let rec = u16::from_le_bytes(leaf[off + 4..off + 6].try_into().unwrap()) as usize;
            if rec < 8 || off + rec > block_size {
                return Err(eio());
            }
            let ino = u32::from_le_bytes(leaf[off..off + 4].try_into().unwrap());
            if ino != 0 && leaf[off + 6] != 0 {
                let nlen = leaf[off + 6] as usize;
                let nm = &leaf[off + 8..off + 8 + nlen];
                let (h, _) = super::htree::dirhash(nm, version, &fs.hash_seed)
                    .ok_or(ERR_BAD_DX_DIR)?;
                map.push((h, off, rec));
            }
            off += rec;
        }
    }
    map.sort_by_key(|e| e.0);

    // Split point: neither half over half full (walk from the end
    // accumulating sizes; a count-halving fallback when one huge entry
    // dominates — reference semantics).
    let mut size = 0usize;
    let mut move_n = 0usize;
    for e in map.iter().rev() {
        if size + e.2 / 2 > block_size / 2 {
            break;
        }
        size += e.2;
        move_n += 1;
    }
    let split = if move_n > 0 && map.len() > move_n {
        map.len() - move_n
    } else {
        map.len() / 2
    };
    if split == 0 || split >= map.len() {
        return Err(eio());
    }
    let hash2 = map[split].0;
    let continued = u32::from(map[split - 1].0 == map[split].0);

    // dx_move_dirents: entries map[split..] move into a fresh block,
    // compacted to minimal rec_len; the LAST entry spans the block end.
    let mut new_leaf = alloc::vec![0u8; block_size];
    {
        let mut to = 0usize;
        let mut last_to = 0usize;
        for e in &map[split..] {
            let off = e.1;
            let nlen = leaf[off + 6] as usize;
            let rec = (8 + nlen + 3) & !3;
            new_leaf[to..to + rec].copy_from_slice(&leaf[off..off + rec]);
            new_leaf[to + 4..to + 6].copy_from_slice(&(rec as u16).to_le_bytes());
            last_to = to;
            to += rec;
        }
        // Span to the block end — RELATIVE length (block_size - last_offset).
        new_leaf[last_to + 4..last_to + 6]
            .copy_from_slice(&((block_size - last_to) as u16).to_le_bytes());
    }

    // dx_pack_dirents on the staying half: compact the live entries in
    // DISK order to minimal rec_len, wipe the moved ones, last entry
    // spans the end.
    let packed_stay = {
        let mut packed = alloc::vec![0u8; block_size];
        let moved: alloc::collections::BTreeSet<usize> =
            map[split..].iter().map(|e| e.1).collect();
        let mut to = 0usize;
        let mut last_to = 0usize;
        let mut off = 0usize;
        while off + 8 <= block_size {
            let rec = u16::from_le_bytes(leaf[off + 4..off + 6].try_into().unwrap()) as usize;
            if rec < 8 || off + rec > block_size {
                break;
            }
            let ino = u32::from_le_bytes(leaf[off..off + 4].try_into().unwrap());
            if ino != 0 && leaf[off + 6] != 0 && !moved.contains(&off) {
                let nlen = leaf[off + 6] as usize;
                let rec_min = (8 + nlen + 3) & !3;
                packed[to..to + rec_min].copy_from_slice(&leaf[off..off + rec_min]);
                packed[to + 4..to + 6].copy_from_slice(&(rec_min as u16).to_le_bytes());
                last_to = to;
                to += rec_min;
            }
            off += rec;
        }
        packed[last_to + 4..last_to + 6]
            .copy_from_slice(&((block_size - last_to) as u16).to_le_bytes());
        packed
    };
    leaf.copy_from_slice(&packed_stay);
    dir_block_seal(fs, dir_ino, &mut leaf);
    dir_block_seal(fs, dir_ino, &mut new_leaf);

    // Append the new leaf (content first, then inode attach — the
    // ordered contract), write the compacted staying half, splice the
    // root, persist it.
    let (new_phys, new_logical) = append_dir_block_phys(fs, dir_ino, dir, &new_leaf)?;
    let stay_phys = get_dir_block_nr(fs, dir, leaf_logical)?;
    write_entry_block_ordered(fs, stay_phys, &leaf)?;
    let root_phys = get_dir_block_nr(fs, dir, 0)?;
    let mut root_vec = read_block_to_vec(fs.device, root_phys, block_size)?;
    dx_insert_block(
        &mut root_vec,
        root_entries_off,
        root_at,
        hash2 + continued,
        new_logical as u32,
    );
    write_entry_block_ordered(fs, root_phys, &root_vec)?;

    // Which half gets the new entry? (do_split: hash >= hash2 → moved.)
    if hash >= hash2 {
        Ok(new_phys)
    } else {
        Ok(get_dir_block_nr(fs, dir, leaf_logical)?)
    }
}

/// make_indexed_dir (reference shape): the directory's single block is
/// full — move the entries (everything after "..") into a fresh leaf,
/// rebuild block 0 as a dx_root pointing at it, set EXT4_INDEX_FL (via
/// the caller's inode copy — add_block_to_inode persists it), then split
/// the full leaf and insert the pending entry.
pub(crate) fn make_indexed_dir(
    fs: &Ext4FileSystem,
    dir_ino: u32,
    dir: &mut Ext4InodeOnDisk,
    name: &[u8],
    new_ino: u32,
    file_type: u8,
) -> Result<(), i32> {
    if fs.metadata_csum {
        return Err(ERR_BAD_DX_DIR);
    }
    let block_size = fs.block_size as usize;

    let root_phys = get_dir_block_nr(fs, dir, 0)?;
    let mut old_block = read_block_to_vec(fs.device, root_phys, block_size)?;
    if old_block.len() < block_size {
        return Err(eio());
    }

    // Entries after ".." move to the leaf verbatim. The entries region
    // starts at 12 + rec_len("..") — Rux's mkdir writes a compact ".."
    // (rec_len 24), the reference a spanning one (blocksize-12), so the
    // offset is parsed, not assumed. The moved chain then ends short of
    // the leaf end by entries_start bytes, and the LAST entry's rec_len
    // is extended to span the whole leaf block (reference make_indexed_dir
    // walks to the last entry and re-points it the same way).
    let rec_dot = u16::from_le_bytes(old_block[4..6].try_into().unwrap()) as usize;
    if rec_dot != 12 {
        return Err(eio());
    }
    let rec_dotdot = u16::from_le_bytes(old_block[16..18].try_into().unwrap()) as usize;
    let entries_start = 12 + rec_dotdot;
    if entries_start + 8 > block_size || entries_start >= block_size {
        return Err(eio());
    }
    let move_len = block_size - entries_start;
    let mut leaf = alloc::vec![0u8; block_size];
    leaf[0..move_len].copy_from_slice(&old_block[entries_start..block_size]);
    {
        // Walk bounded by the MOVED length — everything past it is zeros
        // (fresh block), not chain data.
        let mut off = 0usize;
        let mut last = 0usize;
        while off + 8 <= move_len {
            let rec = u16::from_le_bytes(leaf[off + 4..off + 6].try_into().unwrap()) as usize;
            if rec < 8 || off + rec > move_len {
                return Err(eio());
            }
            last = off;
            off += rec;
        }
        if off != move_len {
            return Err(eio());
        }
        // Extend the last entry (reference: de->rec_len = blocksize - offset).
        leaf[last + 4..last + 6].copy_from_slice(&((block_size - last) as u16).to_le_bytes());
    }

    // Rebuild block 0 as a dx_root. "." and ".."'s header stay; ".."
    // rec_len becomes blocksize-12 so a linear walk stops after it.
    let mut root = alloc::vec![0u8; block_size];
    root[0..24].copy_from_slice(&old_block[0..24]);
    root[16..18].copy_from_slice(&((block_size - 12) as u16).to_le_bytes());
    root[24..28].copy_from_slice(&0u32.to_le_bytes()); // reserved_zero
    root[28] = default_hash_version(fs); // s_def_hash_version, mounted copy
    root[29] = 8; // info_length
    root[30] = 0; // indirect_levels
    root[31] = 0; // unused_flags
    set_countlimit(&mut root, 32, dx_root_limit(block_size), 1);
    set_entry_block(&mut root, 32, 0, 1); // sentinel → leaf block 1

    // Persist: leaf → root → inode flag. The flag goes onto OUR inode
    // copy first so add_block_to_inode's single inode write carries both
    // i_size and the flag (see the module doc for the crash-window note).
    dir.i_flags |= features::EXT4_INDEX_FL;
    let (_leaf_phys, _leaf_logical) = append_dir_block_phys(fs, dir_ino, dir, &leaf)?;
    write_entry_block_ordered(fs, root_phys, &root)?;

    // The new leaf is FULL (it holds the whole original directory), so
    // the pending entry still has nowhere to go: split it (reference
    // make_indexed_dir → do_split) and insert.
    let (hash, frames, leaf_logical) = dx_probe_write(fs, dir, name).ok_or(ERR_BAD_DX_DIR)?;
    if frames.len() != 1 {
        return Err(enospc());
    }
    let target_phys = do_split(
        fs, dir_ino, dir, hash, frames[0].at, frames[0].entries_off, leaf_logical as u64, leaf,
    )?;
    let mut target = read_block_to_vec(fs.device, target_phys, block_size)?;
    if find_entry_space(&target, name.len(), block_size, 0).is_none() {
        return Err(enospc());
    }
    insert_into_leaf(fs, dir_ino, &mut target, target_phys, name, new_ino, file_type)
}

/// Locate an entry through the dx tree for the DELETE path: returns
/// (physical leaf block, offset, inode) — the same tuple the linear
/// find_dir_entry produces, so the leaf edit code is shared. None = the
/// index is unusable (caller falls back to the linear scan).
pub(crate) fn dx_locate(
    fs: &Ext4FileSystem,
    dir: &Ext4InodeOnDisk,
    name: &[u8],
) -> Option<Result<(u64, usize, u32), i32>> {
    let block_size = fs.block_size as usize;
    let (_hash, _frames, leaf_logical) = dx_probe_write(fs, dir, name)?;
    let leaf_phys = match get_dir_block_nr(fs, dir, leaf_logical as u64) {
        Ok(p) => p,
        Err(e) => return Some(Err(e)),
    };
    let leaf = match read_block_to_vec(fs.device, leaf_phys, block_size) {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    let mut off = 0usize;
    while off + 8 <= block_size {
        let rec = u16::from_le_bytes(leaf[off + 4..off + 6].try_into().unwrap_or([0; 2])) as usize;
        if rec < 8 || off + rec > block_size {
            break;
        }
        let ino = u32::from_le_bytes(leaf[off..off + 4].try_into().unwrap_or([0; 4]));
        if ino != 0 {
            let nlen = leaf[off + 6] as usize;
            if off + 8 + nlen <= block_size && &leaf[off + 8..off + 8 + nlen] == name {
                return Some(Ok((leaf_phys, off, ino)));
            }
        }
        off += rec;
    }
    Some(Err(crate::errno::Errno::NoSuchFileOrDirectory.as_neg_i32()))
}
