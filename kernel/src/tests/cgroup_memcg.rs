//! The reclaim interface of the memory manager service on the memory
//! controller: memory.app_score, memory.zswapd_single_memcg_param and
//! memory.avail_buffers.
//!
//! Regression for the missing files (2026-12-23): the service's init writes
//! the score and the ratios of the root memcg and reads them back. With the
//! files absent the init failed, the service published no system ability
//! (1901), and every lookup of it waited out 1.2 s before failing. The I18n
//! ability retried its SetCritical three times inside one synchronous call,
//! which held back the application manager's first load by 3.6 s on the slow
//! boots.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use alloc::string::String;
use alloc::sync::Arc;

use crate::fs::cgroup::{self as cgroupfs, CgroupFileKind};
use crate::sched::cgroup::{self, CgroupNode};
use super::{test_fail, test_group_start, test_pass, test_skip};

fn einval() -> i32 {
    crate::errno::Errno::InvalidArgument.as_neg_i32()
}

fn erange() -> i32 {
    crate::errno::Errno::ResultTooLarge.as_neg_i32()
}


/// The content of control file `kind` of `node`, as text.
fn read(node: &Arc<CgroupNode>, kind: CgroupFileKind) -> Option<String> {
    String::from_utf8(cgroupfs::control_file_content(node, kind).to_vec()).ok()
}

/// The four numbers of memory.zswapd_single_memcg_param in the order the
/// service's regular expression reads them (score, mem2zram ratio, zram2ufs
/// ratio, refault threshold), or None for a missing or malformed line.
fn read_single_param(node: &Arc<CgroupNode>) -> Option<[u64; 4]> {
    let text = read(node, CgroupFileKind::MemoryZswapdSingleMemcgParam)?;
    const LABELS: [&str; 4] = [
        "memcg score:",
        "memcg ub_mem2zram_ratio:",
        "memcg ub_zram2ufs_ratio:",
        "memcg refault_threshold:",
    ];
    let mut lines = text.lines();
    let mut out = [0u64; 4];
    for (slot, label) in out.iter_mut().zip(LABELS) {
        let value = lines.next()?.strip_prefix(label)?.trim();
        *slot = value.parse().ok()?;
    }
    if lines.next().is_some() {
        return None;
    }
    Some(out)
}

/// Does the write path accept `text` for control file `kind` of `node`?
fn write(node: &Arc<CgroupNode>, kind: CgroupFileKind, text: &[u8]) -> bool {
    cgroupfs::write_control_file(node, kind, text) == 0
}

/// Is the write path's answer to `text` exactly `neg_errno` (an errno as the
/// write path returns it: negative)?
fn write_errno(
    node: &Arc<CgroupNode>,
    kind: CgroupFileKind,
    text: &[u8],
    neg_errno: i32,
) -> bool {
    cgroupfs::write_control_file(node, kind, text) == neg_errno
}

pub fn test_cgroup_memcg_interface() {
    test_group_start("cgroup memcg interface");

    let root = match cgroup::cgroup_root() {
        Some(r) => r,
        None => {
            test_skip("cgroup memcg interface", "cgroup root not initialized");
            return;
        }
    };
    const NAME: &str = "ktest-memcg";
    let child = match cgroup::cgroup_create(&root, NAME) {
        Ok(n) => n,
        Err(e) => {
            test_skip(
                "cgroup memcg interface",
                &alloc::format!("{} create failed: {}", NAME, e),
            );
            return;
        }
    };
    const SCORE: CgroupFileKind = CgroupFileKind::MemoryAppScore;
    const PARAM: CgroupFileKind = CgroupFileKind::MemoryZswapdSingleMemcgParam;
    const BUFFERS: CgroupFileKind = CgroupFileKind::AvailBuffers;

    // 1. The files the service writes exist in the root; the buffer file,
    //    a file of the root alone in the reference, in no child.
    let score = |n: &Arc<CgroupNode>| cgroupfs::control_file_of(n, b"memory.app_score");
    let param = |n: &Arc<CgroupNode>| cgroupfs::control_file_of(n, b"memory.zswapd_single_memcg_param");
    let buffers = |n: &Arc<CgroupNode>| cgroupfs::control_file_of(n, b"memory.avail_buffers");
    let files = score(&root) == Some(SCORE)
        && param(&root) == Some(PARAM)
        && buffers(&root) == Some(BUFFERS)
        && score(&child) == Some(SCORE)
        && param(&child) == Some(PARAM)
        && buffers(&child).is_none();
    if files {
        test_pass("cgroup memcg: the three files are in the root, the buffer file in no child");
    } else {
        test_fail("cgroup memcg files", "a file is missing or the buffer file is in a child");
    }

    // 2. A cgroup starts with the reference's values.
    let defaults = read(&root, SCORE).as_deref() == Some("300\n")
        && read_single_param(&root) == Some([300, 60, 10, 50])
        && read_single_param(&child) == Some([300, 60, 10, 50])
        && cgroup::avail_buffers() == (0, 0, 0, 0);
    if defaults {
        test_pass("cgroup memcg: a cgroup starts with the reference's score and ratios");
    } else {
        test_fail("cgroup memcg defaults", "score, a ratio or the buffers differ from the reference");
    }

    // 3. The service's writes of the root memcg: the score file echoes its
    //    number, the parameter file the four the service compares.
    let taken = write(&root, SCORE, b"300\n")
        && read(&root, SCORE).as_deref() == Some("300\n")
        && write(&root, PARAM, b"60 10 50")
        && read_single_param(&root) == Some([300, 60, 10, 50]);
    if taken {
        test_pass("cgroup memcg: the service's writes of the root read back as written");
    } else {
        test_fail("cgroup memcg root writes", "a write failed or a value did not read back");
    }

    // 4. The score bound: an unsigned number up to MEMCG_MAX_APP_SCORE.
    let score_bound = write(&root, SCORE, b"1000")
        && read(&root, SCORE).as_deref() == Some("1000\n")
        && write_errno(&root, SCORE, b"1001", einval())
        && write_errno(&root, SCORE, b"-1", einval())
        && write_errno(&root, SCORE, b"x", einval())
        && write_errno(&root, SCORE, b"300 1", einval())
        && write_errno(&root, SCORE, b"18446744073709551616", erange())
        && write(&root, SCORE, b"+300")
        && write(&root, SCORE, b"0x12c")
        && read(&root, SCORE).as_deref() == Some("300\n");
    if score_bound {
        test_pass("cgroup memcg: the score takes an unsigned number up to 1000, nothing else");
    } else {
        test_fail("cgroup memcg score bound", "a score outside the reference's rules was taken or refused");
    }

    // 5. The ratios: three unsigned numbers, each at most 100; what follows
    //    the third is not looked at, as with the reference's sscanf.
    let ratio_bound = write_errno(&root, PARAM, b"101 10 50", einval())
        && write_errno(&root, PARAM, b"60 101 50", einval())
        && write_errno(&root, PARAM, b"60 10 101", einval())
        && write_errno(&root, PARAM, b"-1 10 50", einval())
        && write_errno(&root, PARAM, b"60 10", einval())
        && write_errno(&root, PARAM, b"60,10,50", einval())
        && write(&root, PARAM, b"100 100 100 trailing words")
        && read_single_param(&root) == Some([300, 100, 100, 100]);
    if ratio_bound {
        test_pass("cgroup memcg: the ratios take three numbers up to 100 each");
    } else {
        test_fail("cgroup memcg ratio bound", "a ratio outside the reference's rules was taken or refused");
    }

    // 6. Each cgroup keeps its own values.
    let own = write(&child, SCORE, b"700")
        && write(&child, PARAM, b"10 20 30")
        && read_single_param(&child) == Some([700, 10, 20, 30])
        && read_single_param(&root) == Some([300, 100, 100, 100]);
    if own {
        test_pass("cgroup memcg: a child's score and ratios leave the root's alone");
    } else {
        test_fail("cgroup memcg per cgroup", "the child's values changed the root's or did not read back");
    }

    // 7. memory.avail_buffers: four numbers, read back with their labels.
    let buffers_taken = write(&root, BUFFERS, b"0 0 0 0")
        && cgroup::avail_buffers() == (0, 0, 0, 0)
        && write(&root, BUFFERS, b"100 50 200 1024")
        && cgroup::avail_buffers() == (100, 50, 200, 1024)
        && read(&root, BUFFERS).as_deref() == Some(
            "avail_buffers: 100\nmin_avail_buffers: 50\nhigh_avail_buffers: 200\n\
             free_swap_threshold: 1024\n",
        );
    if buffers_taken {
        test_pass("cgroup memcg: memory.avail_buffers takes four numbers and reads them back");
    } else {
        test_fail("cgroup memcg avail_buffers", "a write failed or the buffers did not read back");
    }

    // 8. The targets may not cross: the minimum stays under the target and
    //    the high mark, the target under the high mark; a zero one is no
    //    limit. Four numbers are needed, no fewer.
    let crossed = write_errno(&root, BUFFERS, b"50 100 200 0", einval())
        && write_errno(&root, BUFFERS, b"100 200 40 0", einval())
        && write_errno(&root, BUFFERS, b"100 50 40 0", einval())
        && write(&root, BUFFERS, b"100 50 0 0")
        && write_errno(&root, BUFFERS, b"1 2 3", einval())
        && write_errno(&root, BUFFERS, b"1 2 3 x", einval())
        && cgroup::avail_buffers() == (100, 50, 0, 0);
    if crossed {
        test_pass("cgroup memcg: memory.avail_buffers refuses crossed targets");
    } else {
        test_fail("cgroup memcg avail_buffers rules", "a crossed target was taken or an allowed one refused");
    }

    // Back to the values a boot starts with.
    let restored = write(&root, SCORE, b"300")
        && write(&root, PARAM, b"60 10 50")
        && write(&root, BUFFERS, b"0 0 0 0")
        && cgroup::cgroup_rmdir(&root, NAME).is_ok();
    if !restored {
        test_fail("cgroup memcg restore", "the root's values or the child were not restored");
    }
}
