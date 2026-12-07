//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! jbd2 recovery parse drives (tests/jbd2_parse_drives.rs).
//!
//! fs/jbd2/recovery.rs's tag machinery only ever ran inside a real
//! journal replay (which needs a mounted ext4 with a live journal —
//! the in-tree rootfs has none). The parse layer itself is pure data
//! transformation: tags in a descriptor block, the circular-buffer
//! block walk. Driven here on synthetic blocks, all three tag layouts
//! (V3 16-byte full csum; V1/V2 12-byte truncated csum; 32-bit 8-byte
//! truncated csum), together with the commit side's descriptor builder
//! so the two are checked against each other and against a descriptor
//! as the reference writes it.

use crate::fs::jbd2::commit::{build_descriptor_block, descriptor_tag_capacity, TagInput};
use crate::fs::jbd2::recovery::{parse_tag, parse_tag_entries, tag_flags, wrap_block, TagEntry};
use crate::fs::jbd2::types::{
    journal_block_tag3_t, journal_block_tag_t, JBD2_DESCRIPTOR_BLOCK, JBD2_FLAG_ESCAPE,
    JBD2_FLAG_LAST_TAG, JBD2_FLAG_SAME_UUID, JBD2_MAGIC_NUMBER, JBD2_TAG_UUID_BYTES,
};
use core::mem::size_of;

/// Bytes 0..112 of a real descriptor block: the userdata journal of the OH
/// image, sequence 8273, CSUM_V3. Header; a tag for fs block 1059 with no
/// JBD2_FLAG_SAME_UUID followed by the 16-byte UUID (the reference never
/// assigns one, so it is all zero); then tags for fs blocks 1572896, 0,
/// 3670031 and 2 carrying JBD2_FLAG_SAME_UUID, the last one also
/// JBD2_FLAG_LAST_TAG. Read back before the UUID was skipped, those 16
/// bytes came out as a tag of their own, every later tag landed on the
/// wrong journal block, and recovery dropped it as a checksum failure.
const REF_DESC: &str = concat!(
    "c03b3998000000010000205100000423",
    "0000000000000000b2771a4c00000000",
    "00000000000000000000000000180020",
    "00000002000000002ababa0400000000",
    "00000002000000002734351d0038000f",
    "00000002000000005ffd7adf00000002",
    "0000000a00000000a15dda7700000000"
);
const REF_BLOCKS: [u64; 5] = [1059, 1572896, 0, 3670031, 2];
const REF_CSUMS: [u32; 5] = [0xb2771a4c, 0x2ababa04, 0x2734351d, 0x5ffd7adf, 0xa15dda77];

fn hexval(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        _ => c - b'a' + 10,
    }
}

/// Decode an ASCII hex string into `dst`.
fn unhex(s: &str, dst: &mut [u8]) {
    let h = s.as_bytes();
    for i in 0..h.len() / 2 {
        dst[i] = (hexval(h[2 * i]) << 4) | hexval(h[2 * i + 1]);
    }
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn tag_input(blocknr: u64, csum: u32) -> TagInput {
    TagInput { blocknr, csum, escape: false }
}

/// Write a V3 tag (blocknr, flags u32, blocknr_high, csum u32) at `off`.
fn put(blk: &mut [u8], off: usize, blocknr: u64, flags: u32, csum: u32) {
    blk[off..off + 4].copy_from_slice(&(blocknr as u32).to_be_bytes());
    blk[off + 4..off + 8].copy_from_slice(&flags.to_be_bytes());
    blk[off + 8..off + 12].copy_from_slice(&((blocknr >> 32) as u32).to_be_bytes());
    blk[off + 12..off + 16].copy_from_slice(&csum.to_be_bytes());
}

/// Write a V1/V2 tag (blocknr, trunc csum u16, flags u16, blocknr_high) at
/// `off`.
fn put12(blk: &mut [u8], off: usize, blocknr: u64, flags: u16, trunc: u16) {
    blk[off..off + 4].copy_from_slice(&(blocknr as u32).to_be_bytes());
    blk[off + 4..off + 6].copy_from_slice(&trunc.to_be_bytes());
    blk[off + 6..off + 8].copy_from_slice(&flags.to_be_bytes());
    blk[off + 8..off + 12].copy_from_slice(&((blocknr >> 32) as u32).to_be_bytes());
}

pub fn test_jbd2_parse_drives() {
    crate::tests::test_group_start("jbd2: recovery parse drives");

    // ---- the circular-buffer block walk -----------------------------------
    // next of a mid-log block is simply +1
    crate::test_assert!(wrap_block(5, 1, 10) == 6, "jbd2w: mid-log +1");
    // walking past the last log block wraps to the first
    crate::test_assert!(wrap_block(9, 1, 10) == 1, "jbd2w: wrap to first");
    // last-1 wraps; last itself is caller territory (head==tail empty log)
    crate::test_assert!(wrap_block(0, 0, 1) == 0, "jbd2w: single-block log pins");
    // a two-block log alternates
    crate::test_assert!(wrap_block(1, 0, 2) == 0 && wrap_block(0, 0, 2) == 1,
        "jbd2w: two-block alternation");

    let hdr = size_of::<crate::fs::jbd2::types::journal_header_t>();
    let tail = size_of::<crate::fs::jbd2::types::journal_block_tail_t>();
    // the on-disk header is 12 bytes and the checksum tail 4
    crate::test_assert!(hdr == 12 && tail == 4, "jbd2t: header 12, tail 4");
    // the UUID slot behind a tag without JBD2_FLAG_SAME_UUID
    crate::test_assert!(JBD2_TAG_UUID_BYTES == 16, "jbd2t: tag UUID is 16 bytes");

    // ---- a descriptor exactly as the reference writes it (V3) ------------
    let tsz = size_of::<journal_block_tag3_t>();
    crate::test_assert!(tsz == 16, "jbd2t: v3 tag is 16 bytes");
    let mut refblk = [0u8; 4096];
    unhex(REF_DESC, &mut refblk);
    let entries = parse_tag_entries(&refblk, tsz, hdr, tail, 4096);
    crate::test_assert!(entries.len() == REF_BLOCKS.len(), "jbd2r: five tags, not the UUID too");
    let blocks_ok = entries.iter().zip(REF_BLOCKS.iter()).all(|(e, &b)| e.blocknr == b);
    let csums_ok = entries.iter().zip(REF_CSUMS.iter()).all(|(e, &c)| e.csum == Some(c));
    crate::test_assert!(blocks_ok, "jbd2r: tag block numbers");
    crate::test_assert!(csums_ok, "jbd2r: tag full checksums");
    crate::test_assert!(
        entries[0].flags == 0
            && entries[1].flags == JBD2_FLAG_SAME_UUID
            && entries[2].flags == JBD2_FLAG_SAME_UUID
            && entries[3].flags == JBD2_FLAG_SAME_UUID
            && entries[4].flags == (JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG),
        "jbd2r: flags words"
    );
    // field reads agree with the aggregate walk
    let (b, c) = {
        let e = parse_tag(&refblk, hdr, tsz);
        (e.blocknr, e.csum)
    };
    crate::test_assert!(b == 1059 && c == Some(0xb2771a4c), "jbd2r: parse_tag v3");
    crate::test_assert!(tag_flags(&refblk, hdr, tsz) == 0, "jbd2r: v3 flags word at +4");
    // the second tag sits behind the UUID slot, 32 bytes after the first
    crate::test_assert!(tag_flags(&refblk, hdr + tsz + JBD2_TAG_UUID_BYTES, tsz) == JBD2_FLAG_SAME_UUID,
        "jbd2r: second tag sits behind the UUID");

    // ---- the commit side builds that same descriptor ----------------------
    let mut inputs = alloc::vec::Vec::new();
    for i in 0..REF_BLOCKS.len() {
        inputs.push(tag_input(REF_BLOCKS[i], REF_CSUMS[i]));
    }
    let built = build_descriptor_block(0x2051, &[0u8; 16], tsz, &inputs, 4096);
    // byte for byte over the bytes the reference wrote
    crate::test_assert!(&built[..112] == &refblk[..112], "jbd2w: built descriptor equals the reference bytes");
    // the rest of the block is zero padding plus the zeroed tail
    crate::test_assert!(built[112..].iter().all(|&x| x == 0), "jbd2w: descriptor padding and tail are zero");
    let back = parse_tag_entries(&built, tsz, hdr, tail, 4096);
    crate::test_assert!(back.len() == inputs.len(), "jbd2w: built descriptor parses to its tags");
    let round_ok = back
        .iter()
        .zip(inputs.iter())
        .all(|(e, t)| e.blocknr == t.blocknr && e.csum == Some(t.csum) && e.flags & JBD2_FLAG_ESCAPE == 0);
    crate::test_assert!(round_ok, "jbd2w: round trip block number and checksum");
    let last_flags = back[back.len() - 1].flags;
    crate::test_assert!(last_flags == (JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG),
        "jbd2w: last tag of the descriptor carries LAST_TAG");

    // the UUID lands right behind the first tag
    let uuid = [0x5au8; 16];
    let built = build_descriptor_block(7, &uuid, tsz, &[tag_input(1, 1), tag_input(2, 2)], 4096);
    crate::test_assert!(&built[hdr + tsz..hdr + tsz + JBD2_TAG_UUID_BYTES] == &uuid,
        "jbd2w: UUID behind the first tag");
    crate::test_assert!(be32(&built) == JBD2_MAGIC_NUMBER, "jbd2w: descriptor magic");
    crate::test_assert!(be32(&built[4..]) == JBD2_DESCRIPTOR_BLOCK, "jbd2w: descriptor block type");
    crate::test_assert!(be32(&built[8..]) == 7, "jbd2w: descriptor sequence");

    // ---- synthetic V3 tags: escape flag, high block word ------------------
    let mut blk = [0u8; 4096];
    // tag0: block 0x1_0000_0002 (high word carries bit 32), escaped, no SAME_UUID
    put(&mut blk, hdr, 0x1_0000_0002, JBD2_FLAG_ESCAPE, 0xAABBCCDD);
    // tag1: behind the 16 zero bytes of UUID, SAME_UUID | LAST_TAG
    put(&mut blk, hdr + tsz + JBD2_TAG_UUID_BYTES, 77, JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG, 0x11223344);
    let entries = parse_tag_entries(&blk, tsz, hdr, tail, 4096);
    crate::test_assert!(entries.len() == 2, "jbd2t: LAST_TAG stops the walk");
    let e0: &TagEntry = &entries[0];
    crate::test_assert!(e0.blocknr == 0x1_0000_0002, "jbd2t: v3 high word joins blocknr");
    crate::test_assert!(e0.csum == Some(0xAABBCCDD), "jbd2t: v3 full csum");
    crate::test_assert!(e0.flags == JBD2_FLAG_ESCAPE, "jbd2t: v3 ESCAPE read back");
    crate::test_assert!(
        entries[1].blocknr == 77
            && entries[1].csum == Some(0x11223344)
            && entries[1].flags == (JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG),
        "jbd2t: second tag parsed"
    );

    // ---- V1/V2 tags (12 bytes: blocknr, trunc csum u16, flags u16, high) --
    let tsz12 = size_of::<journal_block_tag_t>();
    crate::test_assert!(tsz12 == 12, "jbd2t: v1/v2 tag is 12 bytes");
    let mut blk12 = [0u8; 4096];
    put12(&mut blk12, hdr, 0x2_0000_0003, 0, 0xBEEF);
    let second = hdr + tsz12 + JBD2_TAG_UUID_BYTES;
    put12(&mut blk12, second, 91, (JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG) as u16, 0xDEAD);
    let entries = parse_tag_entries(&blk12, tsz12, hdr, tail, 4096);
    crate::test_assert!(entries.len() == 2, "jbd2t: v2 LAST_TAG stops");
    crate::test_assert!(entries[0].blocknr == 0x2_0000_0003, "jbd2t: v2 high word joins");
    crate::test_assert!(entries[0].csum == Some(0xBEEF), "jbd2t: v2 truncated csum");
    // the flags read comes from the u16 at +6 (after the truncated csum)
    crate::test_assert!(tag_flags(&blk12, hdr, tsz12) == 0, "jbd2t: v2 flags at +6");
    crate::test_assert!(tag_flags(&blk12, second, tsz12) == JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG,
        "jbd2t: v2 LAST_TAG read back");
    let built = build_descriptor_block(
        0,
        &[0u8; 16],
        tsz12,
        &[tag_input(0x2_0000_0003, 0xBEEF), tag_input(91, 0xDEAD)],
        4096,
    );
    // the hand layout has no header: compare from the first tag on
    crate::test_assert!(&built[hdr..second + tsz12] == &blk12[hdr..second + tsz12],
        "jbd2w: v2 built descriptor equals the hand layout");

    // ---- 32-bit V1/V2 tags (8 bytes: blocknr, trunc csum u16, flags u16) ---
    let tsz8 = tsz12 - size_of::<u32>();
    let mut blk8 = [0u8; 4096];
    put12(&mut blk8, hdr, 0x1234, 0, 0x1234);
    let second = hdr + tsz8 + JBD2_TAG_UUID_BYTES;
    put12(&mut blk8, second, 0x5678, (JBD2_FLAG_SAME_UUID | JBD2_FLAG_LAST_TAG) as u16, 0x8765);
    let entries = parse_tag_entries(&blk8, tsz8, hdr, tail, 4096);
    crate::test_assert!(entries.len() == 2 && entries[0].blocknr == 0x1234 && entries[1].blocknr == 0x5678,
        "jbd2t: 32-bit tags behind the UUID");
    let built = build_descriptor_block(
        0,
        &[0u8; 16],
        tsz8,
        &[tag_input(0x1234, 0x1234), tag_input(0x5678, 0x8765)],
        4096,
    );
    let back = parse_tag_entries(&built, tsz8, hdr, tail, 4096);
    crate::test_assert!(back.len() == 2 && back[0].blocknr == 0x1234 && back[1].csum == Some(0x8765),
        "jbd2w: 32-bit round trip");

    // ---- descriptor capacity (the reference commit.c close rule) ----------
    // 4096-byte block, 16-byte tags, 4-byte tail: after 253 tags 20 bytes
    // are left, one short of a further tag plus the UUID slot plus the tail
    let cap = descriptor_tag_capacity(4096, tsz, tail);
    crate::test_assert!(cap == 253, "jbd2c: v3 capacity is 253 tags");
    // a full descriptor parses back to exactly that many tags
    let mut full = alloc::vec::Vec::new();
    for i in 0..cap {
        full.push(tag_input(i as u64 + 1, i as u32 + 1));
    }
    let built = build_descriptor_block(1, &[0u8; 16], tsz, &full, 4096);
    crate::test_assert!(parse_tag_entries(&built, tsz, hdr, tail, 4096).len() == cap,
        "jbd2c: a full descriptor parses to its capacity");
    // 1024-byte block, 8-byte tags, no checksum tail: 1012 - 24 - 8*121 = 28
    // (room for one more), then 20 (not enough)
    crate::test_assert!(descriptor_tag_capacity(1024, tsz8, 0) == 122,
        "jbd2c: 32-bit journal without checksums takes 122 tags per KiB");
    crate::test_assert!(descriptor_tag_capacity(4096, 0, tail) == 0,
        "jbd2c: a zero tag size takes no tags");

    // ---- capacity bound: the walk never crosses the block tail ------------
    // a 512-byte block, 16-byte v3 tags, no LAST flag, none with SAME_UUID:
    // every tag is a 32-byte stride (tag plus UUID slot)
    let mut blk512 = [0u8; 512];
    put(&mut blk512, hdr, 1, 0, 0);
    let n = parse_tag_entries(&blk512, tsz, hdr, tail, 512).len();
    // the last tag must still end before the tail: 12 + 15*32 + 16 = 508
    crate::test_assert!(n == 16, "jbd2t: capacity bound without LAST");
    crate::test_assert!(hdr + (n as usize - 1) * (tsz + JBD2_TAG_UUID_BYTES) + tsz <= 512 - tail,
        "jbd2t: last tag ends before the tail");
}
