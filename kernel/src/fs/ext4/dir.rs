#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! ext4 directory operations

use alloc::vec::Vec;

use crate::errno;

#[repr(C)]
#[derive(Debug, Clone)]
pub struct Ext4DirEntry {
    /// inode number
    pub inode: u32,
    /// record length
    pub rec_len: u16,
    /// name length
    pub name_len: u8,
    /// file type
    pub file_type: u8,
    /// filename
    pub name: [u8; 255],
}

impl Ext4DirEntry {
    /// Minimum directory entry size: inode(4) + rec_len(2) + name_len(1) + file_type(1)
    const MIN_ENTRY_SIZE: usize = 8;

    /// Create directory entry from byte data.
    ///
    /// Fully safe (unsafe-slim L4): every field read is bounds-checked
    /// (the MIN_ENTRY_SIZE gate below); short slices and corrupt
    /// rec_len/name_len yield an all-zero entry, never OOB.
    pub fn from_bytes(bytes: &[u8], block_size: usize) -> Self {
        if bytes.len() < Self::MIN_ENTRY_SIZE {
            return Self {
                inode: 0,
                rec_len: 0,
                name_len: 0,
                file_type: 0,
                name: [0u8; 255],
            };
        }

        let inode = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let rec_len = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
        let mut name_len = bytes[6];
        let file_type = bytes[7];

        if rec_len < 8 || (rec_len as usize) > block_size {
            return Self { inode: 0, rec_len: 0, name_len: 0, file_type: 0, name: [0u8; 255] };
        }
        if name_len as usize + 8 > rec_len as usize {
            name_len = 0;
        }

        let mut name = [0u8; 255];
        if name_len as usize + 8 <= bytes.len() {
            name[..name_len as usize].copy_from_slice(&bytes[8..8 + name_len as usize]);
        }

        Self {
            inode,
            rec_len,
            name_len,
            file_type,
            name,
        }
    }

    /// The record length and the inode number of the entry that starts at
    /// `at` in a directory block, with the guards of `from_bytes`: `None`
    /// when there is no whole entry at `at` or its record length is not
    /// between 8 and the block size. A scan stops on `None` exactly where
    /// it stops on the zero record length of a `from_bytes` entry.
    pub fn record_at(bytes: &[u8], block_size: usize, at: usize) -> Option<(usize, u32)> {
        if at + Self::MIN_ENTRY_SIZE > bytes.len() {
            return None;
        }
        let inode = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let rec_len = u16::from_le_bytes(bytes[at + 4..at + 6].try_into().unwrap()) as usize;
        if rec_len < Self::MIN_ENTRY_SIZE || rec_len > block_size {
            return None;
        }
        Some((rec_len, inode))
    }

    /// Whether the entry at `at` is in use and carries the name `want`.
    /// The name is compared where it lies in the block: a scan passes
    /// every earlier entry of the directory, and building an
    /// `Ext4DirEntry` for each (a zeroed 255-byte name buffer plus the
    /// copy) made one pass over a directory of 11867 entries cost about
    /// 4 s. A name that does not fit its record reads as empty, as it
    /// does through `from_bytes`.
    pub fn carries_name(bytes: &[u8], block_size: usize, at: usize, want: &[u8]) -> bool {
        let Some((rec_len, inode)) = Self::record_at(bytes, block_size, at) else {
            return false;
        };
        let mut name_len = bytes[at + 6] as usize;
        if name_len + Self::MIN_ENTRY_SIZE > rec_len {
            name_len = 0;
        }
        inode != 0
            && name_len + Self::MIN_ENTRY_SIZE <= bytes.len() - at
            && &bytes[at + Self::MIN_ENTRY_SIZE..at + Self::MIN_ENTRY_SIZE + name_len] == want
    }

    /// Get filename
    ///
    /// Returns the name as a string slice. On-disk names from corrupt
    /// filesystems may contain non-UTF-8 bytes; in that case the invalid
    /// bytes are replaced with the Unicode replacement character.
    pub fn get_name(&self) -> alloc::borrow::Cow<'_, str> {
        alloc::string::String::from_utf8_lossy(&self.name[..self.name_len as usize])
    }

    /// Check if directory
    pub fn is_dir(&self) -> bool {
        self.file_type == 2
    }

    /// Check if regular file
    pub fn is_reg(&self) -> bool {
        self.file_type == 1
    }

    /// Check if symbolic link
    pub fn is_symlink(&self) -> bool {
        self.file_type == 7
    }
}

pub mod file_type {
    /// Unknown
    pub const EXT4_FT_UNKNOWN: u8 = 0;
    /// Regular file
    pub const EXT4_FT_REG_FILE: u8 = 1;
    /// Directory
    pub const EXT4_FT_DIR: u8 = 2;
    /// Character device
    pub const EXT4_FT_CHRDEV: u8 = 3;
    /// Block device
    pub const EXT4_FT_BLKDEV: u8 = 4;
    /// FIFO
    pub const EXT4_FT_FIFO: u8 = 5;
    /// Socket
    pub const EXT4_FT_SOCK: u8 = 6;
    /// Symbolic link
    pub const EXT4_FT_SYMLINK: u8 = 7;
}

pub struct Ext4DirIterator {
    /// Block data
    data: Vec<u8>,
    /// Block size
    block_size: usize,
    /// Current offset
    offset: usize,
}

impl Ext4DirIterator {
    /// Create new directory iterator
    pub fn new(data: Vec<u8>, block_size: usize) -> Self {
        Self {
            data,
            block_size,
            offset: 0,
        }
    }
}

impl Iterator for Ext4DirIterator {
    type Item = Ext4DirEntry;

    fn next(&mut self) -> Option<Self::Item> {
        // R14-9 (F6): iteration is a LOOP over deleted entries — the old
        // tail recursion held a ~267-byte Ext4DirEntry per frame and
        // >=50 consecutive inode==0 entries (legitimate after mass
        // unlinks) blew the 16KB kernel stack.
        loop {
            if self.offset >= self.data.len() {
                return None;
            }

            // SAFETY: from_bytes handles short slices internally by returning
            // an empty entry with rec_len=0; we advance past the remaining
            // data to avoid an infinite loop.
            let entry =                 Ext4DirEntry::from_bytes(&self.data[self.offset..], self.block_size)
            ;

            if entry.rec_len == 0 {
                // Truncated or corrupt entry at end of block — stop iterating
                return None;
            }

            self.offset += entry.rec_len as usize;

            if entry.inode != 0 {
                return Some(entry);
            }
            // else: deleted entry — continue the loop.
        }
    }
}

pub fn ext4_find_entry(dir_data: &[u8], block_size: usize, name: &str) -> Result<Ext4DirEntry, i32> {
    let iter = Ext4DirIterator::new(dir_data.to_vec(), block_size);

    for entry in iter {
        if entry.get_name() == name {
            return Ok(entry);
        }
    }

    Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())
}
