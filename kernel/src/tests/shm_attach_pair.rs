//! Two attachments of one System V shared memory segment never merge, and
//! a detach removes the records of its own attachment only (the reference's
//! can_vma_merge_after / _before and ksys_shmdt).
//!
//! The failure of 2026-12-13 (LTP shm_test): two threads attach one segment
//! at adjacent addresses. The merge rule did not ask for offset continuity
//! for shared memory, the two attachments became one record, and the first
//! shmdt() of the pair removed the whole record: the other thread died with
//! SIGSEGV one page before the end of its segment. The merge rule is driven
//! here through `VmaManager::add`, in both orders; the detach through
//! `shmdt_pieces` on a whole attachment, on the fragments an mprotect or a
//! munmap leaves, and next to another attachment of the same segment. The
//! system calls themselves are covered by the guest reproducer
//! (`scripts/test/shmpair_boot.py`): the test task has no address space.

use core::fmt::Debug;

use crate::ipc::sysv_shm::shmdt_pieces;
use crate::mm::page::PAGE_SIZE;
use crate::mm::vma::{Vma, VmaFlags, VmaManager, VmaOrigin, VmaType, VirtAddr};

use super::{test_fail, test_group_start, test_pass};

const SEG: usize = 256 * PAGE_SIZE;
const BASE: usize = 0x20_0000_0000;
/// The identity of one open file in the merge rows.
const FILE: usize = 0xffff8880_1000_0000;

fn at(addr: usize) -> VirtAddr {
    VirtAddr::new(addr)
}

fn flags() -> VmaFlags {
    VmaFlags::from_bits(VmaFlags::READ | VmaFlags::WRITE | VmaFlags::SHARED)
}

/// A shared memory attachment: the record sys_shmat makes.
fn shm(start: usize, end: usize, shmid: i32) -> Vma {
    let mut v = Vma::new(VirtAddr::new(start), VirtAddr::new(end), flags());
    v.set_type(VmaType::SharedMemory);
    v.set_origin(VmaOrigin::from_bits(VmaOrigin::SHM));
    v.set_file_fd(shmid);
    v.set_file_size(SEG as u64);
    v
}

fn anonymous(start: usize, end: usize) -> Vma {
    Vma::new(VirtAddr::new(start), VirtAddr::new(end), flags())
}

/// A file mapping that keeps its file: `file_id` is the identity of the
/// open file (an address, so any two distinct non-zero values are two
/// files).
fn file(start: usize, end: usize, offset: usize, fd: i32, file_id: usize) -> Vma {
    let mut v = Vma::new(VirtAddr::new(start), VirtAddr::new(end), flags());
    v.set_type(VmaType::FileBacked);
    v.set_offset(offset);
    v.set_file_fd(fd);
    v.set_file_id(file_id);
    v
}

fn check_is(name: &str, holds: bool) {
    if holds {
        test_pass(name);
    } else {
        test_fail(name, "assertion failed");
    }
}

fn check_eq<T: PartialEq + Debug>(name: &str, got: T, want: T) {
    if got == want {
        test_pass(name);
    } else {
        test_fail(name, &alloc::format!("got {:?}, want {:?}", got, want));
    }
}

fn manager(vmas: &[Vma]) -> VmaManager {
    let mut m = VmaManager::new();
    for v in vmas {
        m.add(*v).expect("the test's records do not overlap");
    }
    m
}

pub fn test_shm_attach_pair() {
    test_group_start("shm attach pair");

    // The merge rule.
    check_eq(
        "two adjacent anonymous mappings are one record",
        manager(&[anonymous(BASE, BASE + SEG), anonymous(BASE + SEG, BASE + 2 * SEG)]).count(),
        1,
    );
    check_eq(
        "a second attachment behind the first stays its own record",
        manager(&[shm(BASE, BASE + SEG, 7), shm(BASE + SEG, BASE + 2 * SEG, 7)]).count(),
        2,
    );
    check_eq(
        "a second attachment in front of the first stays its own record",
        manager(&[shm(BASE + SEG, BASE + 2 * SEG, 7), shm(BASE, BASE + SEG, 7)]).count(),
        2,
    );
    check_eq(
        "a mapping that continues a file mapping is one record with it",
        manager(&[
            file(BASE, BASE + SEG, 0, 3, FILE),
            file(BASE + SEG, BASE + 2 * SEG, SEG, 3, FILE),
        ])
        .count(),
        1,
    );
    check_eq(
        "two mappings of one file at the same offset stay two records",
        manager(&[
            file(BASE, BASE + SEG, 0, 3, FILE),
            file(BASE + SEG, BASE + 2 * SEG, 0, 3, FILE),
        ])
        .count(),
        2,
    );
    // The reference's vma_merge compares vm_file, never the descriptor
    // number: a number is reused by a later open, and one record would
    // serve both ranges through the first one's file.
    check_eq(
        "two files behind one descriptor number stay two records",
        manager(&[
            file(BASE, BASE + SEG, 0, 3, FILE),
            file(BASE + SEG, BASE + 2 * SEG, SEG, 3, FILE + 0x100),
        ])
        .count(),
        2,
    );
    check_eq(
        "a file mapping that keeps no file merges with nothing",
        manager(&[
            file(BASE, BASE + SEG, 0, 3, FILE),
            file(BASE + SEG, BASE + 2 * SEG, SEG, 3, 0),
        ])
        .count(),
        2,
    );
    {
        // An ashmem mapping is of the shared memory type without a segment.
        let mut a = shm(BASE, BASE + SEG, 7);
        a.set_file_fd(-1);
        let mut b = shm(BASE + SEG, BASE + 2 * SEG, 7);
        b.set_file_fd(-1);
        check_eq("two adjacent ashmem mappings stay two records", manager(&[a, b]).count(), 2);
    }

    // The detach, on three attachments in a row: two of one segment.
    let m = manager(&[
        shm(BASE, BASE + SEG, 7),
        shm(BASE + SEG, BASE + 2 * SEG, 7),
        shm(BASE + 2 * SEG, BASE + 3 * SEG, 8),
    ]);
    check_eq(
        "the first attachment: its own record",
        shmdt_pieces(&m, BASE),
        Some((7, alloc::vec![(BASE, BASE + SEG)])),
    );
    check_eq(
        "the second attachment: its own record, the same segment",
        shmdt_pieces(&m, BASE + SEG),
        Some((7, alloc::vec![(BASE + SEG, BASE + 2 * SEG)])),
    );
    check_eq(
        "the third attachment: its own segment",
        shmdt_pieces(&m, BASE + 2 * SEG),
        Some((8, alloc::vec![(BASE + 2 * SEG, BASE + 3 * SEG)])),
    );
    check_is("an address no attachment starts at: nothing", shmdt_pieces(&m, BASE + 3 * SEG).is_none());
    check_is("an address inside an attachment: nothing", shmdt_pieces(&m, BASE + PAGE_SIZE).is_none());

    // The fragments an mprotect leaves of one attachment (the first two
    // pages read-only), then another attachment of the same segment.
    let whole = shm(BASE, BASE + SEG, 9);
    let head = whole.slice(at(BASE), at(BASE + 2 * PAGE_SIZE));
    let mut tail = whole.slice(at(BASE + 2 * PAGE_SIZE), at(BASE + SEG));
    tail.set_flags(VmaFlags::from_bits(VmaFlags::READ | VmaFlags::SHARED));
    let m = manager(&[head, tail, shm(BASE + SEG, BASE + 2 * SEG, 9)]);
    check_eq(
        "a detach takes every fragment of its attachment and nothing else",
        shmdt_pieces(&m, BASE),
        Some((9, alloc::vec![(BASE, BASE + 2 * PAGE_SIZE), (BASE + 2 * PAGE_SIZE, BASE + SEG)])),
    );
    check_eq(
        "the attachment behind the fragments is detached on its own",
        shmdt_pieces(&m, BASE + SEG),
        Some((9, alloc::vec![(BASE + SEG, BASE + 2 * SEG)])),
    );

    // The first fragment was unmapped by the user: the rest is still an
    // attachment that a detach takes.
    let m = manager(&[tail, shm(BASE + SEG, BASE + 2 * SEG, 9)]);
    check_eq(
        "a detach takes what is left of its attachment",
        shmdt_pieces(&m, BASE),
        Some((9, alloc::vec![(BASE + 2 * PAGE_SIZE, BASE + SEG)])),
    );

    // A record of the same segment that lies beyond the segment's size,
    // and a record whose offset is not its distance: not this attachment.
    let m = manager(&[
        shm(BASE, BASE + SEG, 4),
        shm(BASE + SEG, BASE + 2 * SEG, 5),
        file(BASE + 2 * SEG, BASE + 3 * SEG, 2 * SEG, 4, FILE + 0x200),
        anonymous(BASE + 3 * SEG, BASE + 4 * SEG),
    ]);
    check_eq(
        "another segment's attachment and a file mapping behind it are left alone",
        shmdt_pieces(&m, BASE),
        Some((4, alloc::vec![(BASE, BASE + SEG)])),
    );
    check_is("a file mapping is not an attachment", shmdt_pieces(&m, BASE + 2 * SEG).is_none());
    check_is("an anonymous mapping is not an attachment", shmdt_pieces(&m, BASE + 3 * SEG).is_none());
    {
        // A record that looks like a further fragment of the attachment
        // (same segment, its offset equal to its distance) but lies beyond
        // the segment's size: not this attachment's. Read-only, so that
        // the offset continuity does not make it one record with the first.
        let mut beyond = shm(BASE + SEG, BASE + 2 * SEG, 7);
        beyond.set_offset(SEG);
        beyond.set_flags(VmaFlags::from_bits(VmaFlags::READ | VmaFlags::SHARED));
        let m = manager(&[shm(BASE, BASE + SEG, 7), beyond]);
        check_eq(
            "a record beyond the segment's size is left alone",
            shmdt_pieces(&m, BASE),
            Some((7, alloc::vec![(BASE, BASE + SEG)])),
        );
    }
}
