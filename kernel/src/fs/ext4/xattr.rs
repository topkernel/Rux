//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The extended attributes of an ext4 inode on the disk (fs/ext4/xattr.c
//! and fs/ext4/xattr.h of the reference).
//!
//! The attributes of an inode are kept in one or two places: in the inode
//! itself, after its extra fields (`i_extra_isize`), and in the attribute
//! block that `i_file_acl` names. Either place holds a list of entries,
//! each made of a name index (which stands for the namespace prefix), the
//! name, and the offset and the size of the value. The values are kept at
//! the end of the same place, from its end downwards. The offsets count
//! from the first entry inside the inode, and from the start of the block.
//!
//! This is the read side. An attribute that a task sets is kept in the
//! memory of the inode (fs/xattr.rs).
#![forbid(unsafe_code)]

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::errno::Errno;
use crate::fs::bio;
use crate::fs::ext4::Ext4FileSystem;
use crate::fs::posix_acl;

/// EXT4_XATTR_MAGIC: the first word of both places.
const MAGIC: u32 = 0xEA02_0000;
/// EXT4_GOOD_OLD_INODE_SIZE
const GOOD_OLD_INODE_SIZE: usize = 128;
/// sizeof(struct ext4_xattr_ibody_header)
const IBODY_HEADER_SIZE: usize = 4;
/// sizeof(struct ext4_xattr_header), at the start of the block.
const BLOCK_HEADER_SIZE: usize = 32;
/// An entry (`struct ext4_xattr_entry`): the length of the name, the
/// name index, the offset of the value, the inode that holds the value
/// (0 for a value in the same place), the size of the value, the hash of
/// the name and the value, then the name.
const ENTRY_NAME_LEN: usize = 0;
const ENTRY_NAME_INDEX: usize = 1;
const ENTRY_VALUE_OFFS: usize = 2;
const ENTRY_VALUE_INUM: usize = 4;
const ENTRY_VALUE_SIZE: usize = 8;
const ENTRY_SIZE: usize = 16;
/// EXT4_XATTR_PAD
const PAD: usize = 4;
/// EXT4_XATTR_SIZE_MAX
const VALUE_SIZE_MAX: usize = 1 << 24;

/// EXT4_XATTR_LEN: an entry with a name of `name_len` bytes, padded.
const fn entry_len(name_len: usize) -> usize {
    (name_len + PAD - 1 + ENTRY_SIZE) & !(PAD - 1)
}

/// EXT4_XATTR_SIZE: the room a value of `size` bytes takes, padded.
const fn value_room(size: usize) -> usize {
    (size + PAD - 1) & !(PAD - 1)
}

fn u16_at(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

/// One entry of the disk form: the name index, the name without its
/// prefix, and the value.
pub struct RawEntry {
    pub index: u8,
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}

/// The prefix that stands for a name index (`ext4_xattr_prefix`). An
/// index without one is not reported: the reference lists no name for an
/// index that has no handler.
pub fn prefix(index: u8) -> Option<&'static [u8]> {
    Some(match index {
        1 => b"user.",
        2 => b"system.posix_acl_access",
        3 => b"system.posix_acl_default",
        4 => b"trusted.",
        6 => b"security.",
        10 => b"gnu.",
        _ => return None,
    })
}

/// The whole name of an entry: its prefix and its name.
pub fn full_name(index: u8, name: &[u8]) -> Option<Vec<u8>> {
    let head = prefix(index)?;
    let mut full = Vec::with_capacity(head.len() + name.len());
    full.extend_from_slice(head);
    full.extend_from_slice(name);
    Some(full)
}

/// The entries between `first` and `end` of `buf`, whose values count
/// from `value_start`: `check_xattrs` and `ext4_xattr_list_entries` of
/// the reference on a byte slice. A list that runs past the end, a name
/// with a NUL in it, or a value that overlaps the entries or runs past
/// the end is an error. An entry whose value is kept in an inode of its
/// own (`e_value_inum`, the large attributes) is left out.
pub fn entries(
    buf: &[u8],
    first: usize,
    value_start: usize,
    end: usize,
) -> Result<Vec<RawEntry>, Errno> {
    let bad = Err(Errno::IOError);
    if first > end || value_start > end || end > buf.len() || first + 4 > end {
        return bad;
    }
    let last_entry = |pos: usize| buf[pos..pos + 4] == [0; 4];

    // The end of the list of names.
    let mut pos = first;
    while !last_entry(pos) {
        if pos + ENTRY_SIZE > end {
            return bad;
        }
        let next = pos + entry_len(buf[pos] as usize);
        if next >= end {
            return bad;
        }
        let name = &buf[pos + ENTRY_SIZE..pos + ENTRY_SIZE + buf[pos] as usize];
        if name.contains(&0) {
            return bad;
        }
        pos = next;
    }

        let mut list = Vec::new();
        let mut pos = first;
        while !last_entry(pos) {
            let index = buf[pos + ENTRY_NAME_INDEX];
            let name_len = buf[pos + ENTRY_NAME_LEN] as usize;
            let step = entry_len(name_len);
            let value_offs = u16_at(buf, pos + ENTRY_VALUE_OFFS) as usize;
            let value_inum = u32_at(buf, pos + ENTRY_VALUE_INUM);
            let size = u32_at(buf, pos + ENTRY_VALUE_SIZE) as usize;
            let name = buf[pos + ENTRY_SIZE..pos + ENTRY_SIZE + name_len].to_vec();
            let value = if size == 0 {
                Vec::new()
            } else if value_inum != 0 {
                pos += step;
                continue;
            } else {
                if size > VALUE_SIZE_MAX || value_offs > end - value_start {
                    return bad;
                }
                let at = value_start + value_offs;
                if at < pos + 4 || size > end - at || value_room(size) > end - at {
                    return bad;
                }
                buf[at..at + size].to_vec()
            };
            list.push(RawEntry { index, name, value });
            pos += step;
        }
        Ok(list)
    }

/// The block of the inode table that holds `ino`, and the offset of the
/// inode in it.
fn inode_location(fs: &Ext4FileSystem, ino: u32) -> Result<(u64, usize), Errno> {
    if ino == 0 || ino > fs.total_inodes || fs.inodes_per_group == 0 {
        return Err(Errno::IOError);
    }
    if fs.inode_size == 0 || fs.inode_size as u32 > fs.block_size {
        return Err(Errno::IOError);
    }
    let group = (ino - 1) / fs.inodes_per_group;
    let index = (ino - 1) % fs.inodes_per_group;
    let table = {
        let descs = fs.group_descs.lock();
        let desc = descs.get(group as usize).ok_or(Errno::IOError)?;
        (desc.bg_inode_table_lo as u64) | ((desc.bg_inode_table_hi as u64) << 32)
    };
    let per_block = fs.block_size / fs.inode_size as u32;
    Ok((
        table + (index / per_block) as u64,
        ((index % per_block) * fs.inode_size as u32) as usize,
    ))
}

/// The entries in the inode itself, after its extra fields
/// (`ext4_xattr_ibody_get`).
fn ibody_entries(fs: &Ext4FileSystem, ino: u32) -> Result<Vec<RawEntry>, Errno> {
    let (block, offset) = inode_location(fs, ino)?;
    let bh = bio::bread(fs.device, block).ok_or(Errno::IOError)?;
    let found = {
        let data = bio::bh_data(&bh);
        let end = offset + fs.inode_size as usize;
        if end > data.len() {
            Err(Errno::IOError)
        } else {
            ibody_in(&data[offset..end])
        }
    };
    bio::brelse(bh);
    found
}

/// The entries in the bytes of one inode: the magic after its extra
/// fields, then the list (`ext4_xattr_ibody_get`). An inode without the
/// room for them has none.
pub fn ibody_in(inode: &[u8]) -> Result<Vec<RawEntry>, Errno> {
    if inode.len() < GOOD_OLD_INODE_SIZE + 2 {
        return Ok(Vec::new());
    }
    let extra = u16_at(inode, GOOD_OLD_INODE_SIZE) as usize;
    let header = GOOD_OLD_INODE_SIZE + extra;
    // EXT4_INODE_HAS_XATTR_SPACE: the extra fields exist, and the header
    // and the last entry fit in the inode.
    if extra == 0 || header + IBODY_HEADER_SIZE + 4 > inode.len() {
        return Ok(Vec::new());
    }
    if u32_at(inode, header) != MAGIC {
        return Err(Errno::IOError);
    }
    entries(inode, header + IBODY_HEADER_SIZE, header + IBODY_HEADER_SIZE, inode.len())
}

/// The checksum of an attribute block (`ext4_xattr_block_csum`): the
/// crc32c of the number of the block, the first 16 bytes of the header,
/// four zero bytes, and the rest of the block after the checksum, each
/// one continuing the one before.
pub fn block_csum(seed: u32, block: u64, buf: &[u8]) -> u32 {
    let csum = crate::fs::ext4::csum::crc32c(seed, &block.to_le_bytes());
    let csum = crate::fs::ext4::csum::crc32c(csum, &buf[..16]);
    let csum = crate::fs::ext4::csum::crc32c(csum, &[0; 4]);
    crate::fs::ext4::csum::crc32c(csum, &buf[20..])
}

/// The entries of the attribute block (`ext4_xattr_block_get`): the
/// magic, one block in the header, and the checksum when the filesystem
/// carries it. A block number of 0 means there is no block.
pub fn block_entries(fs: &Ext4FileSystem, file_acl: u64) -> Result<Vec<RawEntry>, Errno> {
    if file_acl == 0 {
        return Ok(Vec::new());
    }
    let bh = bio::bread(fs.device, file_acl).ok_or(Errno::IOError)?;
    let found = {
        let data = bio::bh_data(&bh);
        if data.len() < BLOCK_HEADER_SIZE
            || u32_at(data, 0) != MAGIC
            || u32_at(data, 8) != 1
            || (fs.metadata_csum && block_csum(fs.csum_seed, file_acl, data) != u32_at(data, 16))
        {
            Err(Errno::IOError)
        } else {
            entries(data, BLOCK_HEADER_SIZE, 0, data.len())
        }
    };
    bio::brelse(bh);
    found
}

/// The attributes of the inode `ino` as whole names and values, in the
/// order of the names: those of its attribute block and those of the
/// inode itself. A name that is in both places is answered from the
/// inode, as `ext4_xattr_get` does.
pub fn read(
    fs: &Ext4FileSystem,
    ino: u32,
    file_acl: u64,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, Errno> {
    let mut map = BTreeMap::new();
    for place in [block_entries(fs, file_acl)?, ibody_entries(fs, ino)?] {
        for entry in place {
            if let Some(name) = full_name(entry.index, &entry.name) {
                // The two access lists are kept on the disk in their short
                // form; the attribute has eight bytes per entry. One that
                // does not read, or is empty, is no list.
                let value = match entry.index {
                    2 | 3 => match posix_acl::from_disk(&entry.value) {
                        Ok(list) => posix_acl::to_xattr(&list),
                        Err(_) => continue,
                    },
                    _ => entry.value,
                };
                map.insert(name, value);
            }
        }
    }
    Ok(map.into_iter().collect())
}
