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
//! block walk. Driven here on synthetic blocks, both tag layouts
//! (V3 16-byte full csum; V1/V2 12-byte truncated csum).

use crate::fs::jbd2::recovery::{parse_tag, parse_tag_entries, tag_flags, wrap_block, TagEntry};
use crate::fs::jbd2::types::{journal_block_tag3_t, journal_block_tag_t, JBD2_FLAG_LAST_TAG};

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

    // ---- V3 tags (16 bytes: blocknr, flags u32, high, full csum) ----------
    let tsz = core::mem::size_of::<journal_block_tag3_t>();
    crate::test_assert!(tsz == 16, "jbd2t: v3 tag is 16 bytes");
    let mut blk = [0u8; 1024];
    // descriptor header consumes hdr_size=16; tail csum consumes 4
    let (hdr, tail) = (16usize, 4usize);
    let put = |blk: &mut [u8], off: usize, blocknr: u64, flags: u32, csum: u32| {
        blk[off..off + 4].copy_from_slice(&(blocknr as u32).to_be_bytes());
        blk[off + 4..off + 8].copy_from_slice(&flags.to_be_bytes());
        blk[off + 8..off + 12].copy_from_slice(&((blocknr >> 32) as u32).to_be_bytes());
        blk[off + 12..off + 16].copy_from_slice(&csum.to_be_bytes());
    };
    // tag0: block 0x1_0000_0002 (high word carries bit 32), no LAST
    put(&mut blk, hdr, 0x1_0000_0002, 0, 0xAABBCCDD);
    // tag1: small block, LAST_TAG set
    put(&mut blk, hdr + 16, 77, JBD2_FLAG_LAST_TAG, 0x11223344);
    let entries = parse_tag_entries(&blk, tsz, hdr, tail, 1024);
    crate::test_assert!(entries.len() == 2, "jbd2t: LAST_TAG stops the walk");
    let e0: &TagEntry = &entries[0];
    crate::test_assert!(e0.blocknr == 0x1_0000_0002, "jbd2t: v3 high word joins blocknr");
    crate::test_assert!(e0.csum == Some(0xAABBCCDD), "jbd2t: v3 full csum");
    crate::test_assert!(entries[1].blocknr == 77 && entries[1].csum == Some(0x11223344),
        "jbd2t: second tag parsed");
    // field reads agree with the aggregate walk
    let (b, c) = { let e = parse_tag(&blk, hdr, tsz); (e.blocknr, e.csum) };
    crate::test_assert!(b == 0x1_0000_0002 && c == Some(0xAABBCCDD), "jbd2t: parse_tag v3");
    crate::test_assert!(tag_flags(&blk, hdr, tsz) == 0, "jbd2t: v3 flags word at +4");

    // ---- V1/V2 tags (12 bytes: blocknr, trunc csum u16, flags u16, high) --
    let tsz12 = core::mem::size_of::<journal_block_tag_t>();
    crate::test_assert!(tsz12 == 12, "jbd2t: v1/v2 tag is 12 bytes");
    let mut blk12 = [0u8; 1024];
    let put12 = |blk: &mut [u8], off: usize, blocknr: u64, flags: u16, trunc: u16| {
        blk[off..off + 4].copy_from_slice(&(blocknr as u32).to_be_bytes());
        blk[off + 4..off + 6].copy_from_slice(&trunc.to_be_bytes());
        blk[off + 6..off + 8].copy_from_slice(&flags.to_be_bytes());
        blk[off + 8..off + 12].copy_from_slice(&((blocknr >> 32) as u32).to_be_bytes());
    };
    put12(&mut blk12, hdr, 0x2_0000_0003, 0, 0xBEEF);
    put12(&mut blk12, hdr + 12, 91, JBD2_FLAG_LAST_TAG as u16, 0xDEAD);
    let entries = parse_tag_entries(&blk12, tsz12, hdr, tail, 1024);
    crate::test_assert!(entries.len() == 2, "jbd2t: v2 LAST_TAG stops");
    crate::test_assert!(entries[0].blocknr == 0x2_0000_0003, "jbd2t: v2 high word joins");
    crate::test_assert!(entries[0].csum == Some(0xBEEF), "jbd2t: v2 truncated csum");
    // the flags read comes from the u16 at +6 (after the truncated csum)
    crate::test_assert!(tag_flags(&blk12, hdr, tsz12) == 0, "jbd2t: v2 flags at +6");
    crate::test_assert!(tag_flags(&blk12, hdr + 12, tsz12) == JBD2_FLAG_LAST_TAG,
        "jbd2t: v2 LAST_TAG read back");

    // ---- capacity bound: the walk never crosses the block tail ------------
    // a 512-byte block, 16-byte v3 tags, no LAST flag: floor((512-16-4)/16)
    let mut blk512 = [0u8; 512];
    put(&mut blk512, hdr, 1, 0, 0);
    let n = parse_tag_entries(&blk512, tsz, hdr, tail, 512).len();
    crate::test_assert!(n == (512 - hdr - tail) / tsz, "jbd2t: capacity bound without LAST");
}
