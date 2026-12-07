//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! ext4 directory inode time stamp (tests/ext4_dir_times.rs).
//!
//! `stamp_dir_inode_times` is the create-side step that writes a
//! directory's ctime/mtime into its inode-table block. On a metadata_csum
//! filesystem the slot has to verify again afterwards: `read_inode`
//! rejects a bad checksum with EIO, and that failure reached userspace as
//! every unlink, rmdir and mkdir in a directory returning EIO once a file
//! had been created in it. Driven here on a synthetic inode-table block,
//! through the same seal/verify helpers the read and write paths use.

use super::{test_group_start};
use crate::fs::ext4::csum::{inode_csum_ok, inode_csum_set};
use crate::fs::ext4::namei::stamp_dir_inode_times;

fn rd32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn wr32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

// Field offsets of the on-disk inode (struct ext4_inode).
const ATIME: usize = 8;
const CTIME: usize = 12;
const MTIME: usize = 16;
const DTIME: usize = 20;

/// Build an inode-table block holding one sealed directory inode in slot
/// `slot` of 256-byte inodes; every other byte is 0xaa.
fn table_block(slot: usize, ino: u32, seed: u32) -> alloc::vec::Vec<u8> {
    let mut block = alloc::vec![0xaau8; 4096];
    {
        let s = &mut block[slot..slot + 256];
        wr32(s, ATIME, 7);
        wr32(s, CTIME, 5);
        wr32(s, MTIME, 6);
        wr32(s, DTIME, 0);
        wr32(s, 100, 0x1234_5678); // i_generation
        s[128..130].copy_from_slice(&32u16.to_le_bytes()); // i_extra_isize
        // inline xattr bytes beyond the 172-byte struct prefix
        for (i, b) in s.iter_mut().skip(160).enumerate() {
            *b = i as u8;
        }
        inode_csum_set(seed, ino, s);
    }
    block
}

pub fn test_ext4_dir_times() {
    test_group_start("ext4 directory inode time stamp");

    const INODE_SIZE: usize = 256;
    const SLOT: usize = 5 * INODE_SIZE;
    let ino = 786445u32;
    // crc32c(~0, s_uuid) of the image the bug was found on
    let seed = 0xe4afbebau32;

    let block = table_block(SLOT, ino, seed);
    crate::test_assert!(inode_csum_ok(seed, ino, &block[SLOT..SLOT + INODE_SIZE]),
        "ext4d: fresh slot verifies");

    // ---- stamp on a checksumming filesystem ------------------------------
    let mut block = block;
    stamp_dir_inode_times(&mut block, SLOT, INODE_SIZE, ino, 46, true, seed);
    let s = &block[SLOT..SLOT + INODE_SIZE];
    crate::test_assert!(rd32(s, CTIME) == 46, "ext4d: ctime stamped");
    crate::test_assert!(rd32(s, MTIME) == 46, "ext4d: mtime stamped");
    // i_dtime follows i_mtime: a live directory must keep dtime 0
    crate::test_assert!(rd32(s, DTIME) == 0, "ext4d: dtime untouched");
    crate::test_assert!(rd32(s, ATIME) == 7, "ext4d: atime untouched");
    crate::test_assert!(inode_csum_ok(seed, ino, s), "ext4d: stamped slot verifies");
    // the seal covers the whole slot, not the 172-byte struct prefix
    let mut probe = s.to_vec();
    probe[200] ^= 1;
    crate::test_assert!(!inode_csum_ok(seed, ino, &probe), "ext4d: bytes past the prefix are covered");
    // the neighbouring slots are untouched
    crate::test_assert!(
        block[..SLOT].iter().all(|&b| b == 0xaa) && block[SLOT + INODE_SIZE..].iter().all(|&b| b == 0xaa),
        "ext4d: neighbouring slots untouched"
    );

    // ---- the same stamp on a filesystem without checksums ----------------
    let mut block = table_block(SLOT, ino, seed);
    let before = rd32(&block[SLOT..], 124) | (u32::from(block[SLOT + 130]) << 16);
    stamp_dir_inode_times(&mut block, SLOT, INODE_SIZE, ino, 47, false, seed);
    let s = &block[SLOT..SLOT + INODE_SIZE];
    let after = rd32(s, 124) | (u32::from(s[130]) << 16);
    crate::test_assert!(rd32(s, CTIME) == 47 && rd32(s, MTIME) == 47 && rd32(s, DTIME) == 0,
        "ext4d: stamp without checksums");
    crate::test_assert!(before == after, "ext4d: no seal without checksums");

    // ---- a slot that does not fit the block is left alone ----------------
    let mut block = table_block(SLOT, ino, seed);
    let snapshot = block.clone();
    stamp_dir_inode_times(&mut block, 4096 - 100, INODE_SIZE, ino, 48, true, seed);
    crate::test_assert!(block == snapshot, "ext4d: slot past the block end is ignored");
}
