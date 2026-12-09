//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The extended attributes of an ext4 inode, read from the disk
//! (tests/ext4_xattr.rs).
//!
//! The bytes are those of two directories of the userdata image of the
//! OH system. `/service/el1/100` (inode 393719) keeps its one attribute
//! in the inode. `/service/el1/public/database` (inode 393264) keeps its
//! first attribute in the inode and its second one in the attribute
//! block 1605178, which three inodes share (`h_refcount` is 3).

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use super::{test_fail, test_group_start, test_pass};
use crate::fs::ext4::xattr;

const NAME: &str = "ext4 extended attributes on the disk";

/// The inode 393719: 256 bytes, 32 bytes of extra fields, the magic at
/// 160, one entry at 164 (the name `selinux`, index 6, a value of 36
/// bytes at its offset 56 from the entry), the last entry at 188, the
/// value at 220.
const INODE_393719: [u8; 256] = [
    0xc9, 0x41, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x54, 0x5e, 0xaf, 0x6a, 0x54, 0x5e, 0xaf, 0x6a,
    0x54, 0x5e, 0xaf, 0x6a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x00, 0x08, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x08, 0x00, 0x08, 0x00, 0x00, 0x00, 0x0a, 0xf3, 0x01, 0x00, 0x04, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xa0, 0x7f, 0x18, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0xbc, 0x7d, 0x90, 0xa3, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8d, 0xd0, 0x00, 0x00,
    0x20, 0x00, 0x70, 0xde, 0x0c, 0xf1, 0x5d, 0xa8, 0x0c, 0xf1, 0x5d, 0xa8, 0x0c, 0xf9, 0x03, 0x9b,
    0x54, 0x5e, 0xaf, 0x6a, 0x0c, 0xf9, 0x03, 0x9b, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x02, 0xea, 0x07, 0x06, 0x38, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x73, 0x65, 0x6c, 0x69, 0x6e, 0x75, 0x78, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x75, 0x3a, 0x6f, 0x62,
    0x6a, 0x65, 0x63, 0x74, 0x5f, 0x72, 0x3a, 0x64, 0x61, 0x74, 0x61, 0x5f, 0x73, 0x65, 0x72, 0x76,
    0x69, 0x63, 0x65, 0x5f, 0x65, 0x6c, 0x31, 0x5f, 0x66, 0x69, 0x6c, 0x65, 0x3a, 0x73, 0x30, 0x00,
];

/// The start of the attribute block 1605178, to the end of its list of
/// entries: the header of 32 bytes, one entry at 32, the last entry at
/// 56. The rest of the block is zero up to the value, at 0xfec.
const BLOCK_HEAD: [u8; 64] = [
    0x00, 0x00, 0x02, 0xea, 0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xde, 0xfc, 0x2d, 0xd9,
    0xcc, 0x90, 0x3b, 0xc2, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x06, 0x06, 0xec, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0xde, 0xfc, 0x2d, 0xd9,
    0x73, 0x65, 0x68, 0x61, 0x73, 0x68, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
/// The last 20 bytes of the block: the value of the entry.
const BLOCK_TAIL: [u8; 20] = [
    0x0f, 0xb7, 0x68, 0x06, 0x28, 0x71, 0x41, 0x0a, 0x18, 0x75, 0x44, 0x41, 0x77, 0x84, 0xd2, 0x80,
    0x3f, 0x54, 0x56, 0xe1,
];
const BLOCK: u64 = 1_605_178;
/// The checksum seed of the image: the crc32c of its uuid
/// (83b5415d-415c-4662-b986-c94d113c74ee); `s_checksum_seed` is 0.
const SEED: u32 = 0xe4af_beba;

const LABEL: &[u8] = b"u:object_r:data_service_el1_file:s0\0";

/// The attribute block rebuilt from its two ends.
fn block() -> Vec<u8> {
    let mut buf = vec![0u8; 4096];
    buf[..BLOCK_HEAD.len()].copy_from_slice(&BLOCK_HEAD);
    buf[4096 - BLOCK_TAIL.len()..].copy_from_slice(&BLOCK_TAIL);
    buf
}

fn names(list: impl AsRef<[xattr::RawEntry]>) -> Vec<(u8, Vec<u8>, usize)> {
    list.as_ref().iter().map(|e| (e.index, e.name.clone(), e.value.len())).collect()
}

fn le16(v: u16) -> [u8; 2] {
    v.to_le_bytes()
}

fn le32(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

pub fn test_ext4_xattr() {
    test_group_start(NAME);

    macro_rules! check {
        ($name:expr, $cond:expr, $($arg:tt)*) => {
            if $cond {
                test_pass($name);
            } else {
                test_fail($name, &format!($($arg)*));
            }
        };
    }

    // ---- the attributes in the inode ---------------------------------------
    let inside = xattr::ibody_in(&INODE_393719);
    check!("ext4 xattr: the entry in the inode",
        matches!(&inside, Ok(l) if names(l) == vec![(6, b"selinux".to_vec(), 36)]),
        "the entry in the inode is {:?}", inside.as_ref().map(names));
    check!("ext4 xattr: the value of the entry in the inode",
        matches!(&inside, Ok(l) if l.len() == 1 && l[0].value == LABEL),
        "the value is {:?}", inside.as_ref().ok().and_then(|l| l.first()).map(|e| e.value.clone()));

    // ---- the attributes in the block ---------------------------------------
    let buf = block();
    let outside = xattr::entries(&buf, 32, 0, buf.len());
    check!("ext4 xattr: the entry in the attribute block",
        matches!(&outside, Ok(l) if names(l) == vec![(6, b"sehash".to_vec(), 20)]),
        "the entry in the block is {:?}", outside.as_ref().map(names));
    check!("ext4 xattr: the value of the entry in the block",
        outside.as_ref().ok().and_then(|l| l.first()).map(|e| e.value.as_slice())
            == Some(BLOCK_TAIL.as_slice()),
        "the value is {:?}", outside.as_ref().ok().and_then(|l| l.first()).map(|e| e.value.clone()));
    check!("ext4 xattr: the checksum of the attribute block",
        xattr::block_csum(SEED, BLOCK, &buf) == 0xc23b_90cc,
        "the checksum is {:#x}", xattr::block_csum(SEED, BLOCK, &buf));
    let mut changed = buf.clone();
    changed[40] ^= 1;
    check!("ext4 xattr: the checksum of a changed block",
        xattr::block_csum(SEED, BLOCK, &changed) != 0xc23b_90cc,
        "the checksum did not change");

    // ---- the name of an entry ----------------------------------------------
    check!("ext4 xattr: the prefix of a name index",
        xattr::full_name(1, b"test").as_deref() == Some(b"user.test".as_slice())
            && xattr::full_name(2, b"").as_deref() == Some(b"system.posix_acl_access".as_slice())
            && xattr::full_name(3, b"").as_deref() == Some(b"system.posix_acl_default".as_slice())
            && xattr::full_name(4, b"test").as_deref() == Some(b"trusted.test".as_slice())
            && xattr::full_name(6, b"selinux").as_deref() == Some(b"security.selinux".as_slice())
            && xattr::full_name(10, b"test").as_deref() == Some(b"gnu.test".as_slice()),
        "a prefix is wrong");
    check!("ext4 xattr: an index without a prefix has no name",
        (0..=11).filter(|i| xattr::full_name(*i, b"").is_none()).collect::<Vec<u8>>()
            == vec![0, 5, 7, 8, 9, 11],
        "the indexes without a prefix are {:?}",
        (0..=11).filter(|i| xattr::full_name(*i, b"").is_none()).collect::<Vec<u8>>());

    // ---- what does not read ------------------------------------------------
    let mut bad = INODE_393719;
    bad[180] = 0;    // a NUL in the name
    check!("ext4 xattr: a name with a NUL in it does not read",
        xattr::ibody_in(&bad).is_err(),
        "the inode read");
    let mut bad = INODE_393719;
    bad[166..168].copy_from_slice(&le16(0xff));    // the value past the end
    check!("ext4 xattr: a value past the end does not read",
        xattr::ibody_in(&bad).is_err(),
        "the inode read");
    let mut bad = INODE_393719;
    bad[166..168].copy_from_slice(&le16(0));    // the value over the entry
    check!("ext4 xattr: a value over the entries does not read",
        xattr::ibody_in(&bad).is_err(),
        "the inode read");
    let mut bad = INODE_393719;
    bad[188] = 200;    // a list that runs past the end of the inode
    check!("ext4 xattr: a list that runs past the end does not read",
        xattr::ibody_in(&bad).is_err(),
        "the inode read");
    let mut bad = INODE_393719;
    bad[168..172].copy_from_slice(&le32(5));    // the value in an inode of its own
    check!("ext4 xattr: an entry whose value is in another inode is left out",
        matches!(xattr::ibody_in(&bad), Ok(ref l) if l.is_empty()),
        "the entry is {:?}", xattr::ibody_in(&bad).map(names));
    let mut none = INODE_393719;
    none[128..130].copy_from_slice(&le16(0));    // no extra fields
    check!("ext4 xattr: an inode without extra fields has none in the inode",
        matches!(xattr::ibody_in(&none), Ok(ref l) if l.is_empty()),
        "the entry is {:?}", xattr::ibody_in(&none).map(names));
    check!("ext4 xattr: an inode of 128 bytes has none in the inode",
        matches!(xattr::ibody_in(&INODE_393719[..128]), Ok(ref l) if l.is_empty()),
        "the entry is {:?}", xattr::ibody_in(&INODE_393719[..128]).map(names));
    let mut bad = INODE_393719;
    bad[163] = 0;    // the magic (00 00 02 ea)
    check!("ext4 xattr: a wrong magic does not read",
        xattr::ibody_in(&bad).is_err(),
        "the inode read");
}
