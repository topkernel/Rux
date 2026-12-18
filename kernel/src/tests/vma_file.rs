//! A mapping's file is installed with its record: `VmaFile::set_on`
//! puts the descriptor, the size, the offset and the open file's
//! identity on a record in one step, and a record made that way merges
//! only with a record of the same open file (the reference sets
//! `vm_file` and `vm_pgoff` before it links a VMA, and `vma_merge`
//! compares `vm_file`).
//!
//! The failure of 2026-12-18 (LTP mmap1): `sys_mmap` inserted the record
//! first and patched the file attributes on in a second lock hold. For
//! that window the record was a file mapping without a file for every
//! other thread of the process; the page fault handler found no file arm
//! that takes a descriptor of -1 and mapped a writable zero page, and
//! the stores of the mapping went there instead of into the file's page.
//! The system call itself is covered by the guest reproducer
//! (`run/probes/mmviews_probe.c` of the ltp-autoreap worktree) and by
//! LTP mmap1; the test task has no address space, so the rule is driven
//! through `Vma::can_merge` and `VmaManager::add`.

use alloc::sync::Arc;

use crate::fs::file::{File, FileFlags};
use crate::mm::mm_struct::VmaFile;
use crate::mm::page::{VirtAddr, PAGE_SIZE};
use crate::mm::vma::{Vma, VmaFlags, VmaManager, VmaType};

use super::{test_fail, test_group_start, test_pass};

const BASE: usize = 0x20_0000_0000;
const SEG: usize = 256 * PAGE_SIZE;
const SIZE: u64 = 1025;

fn flags() -> VmaFlags {
    VmaFlags::from_bits(VmaFlags::READ | VmaFlags::WRITE | VmaFlags::SHARED)
}

/// The record `MmStruct::mmap` inserts for a mapping of `file` at
/// `start`: range, flags and type as the mmap paths build them, then
/// the file in one step.
fn mapped(start: usize, file: &VmaFile) -> Vma {
    let mut v = Vma::new(VirtAddr::new(start), VirtAddr::new(start + SEG), flags());
    v.set_type(VmaType::FileBacked);
    file.set_on(&mut v);
    v
}

fn count(records: &[Vma]) -> usize {
    let mut m = VmaManager::new();
    for v in records {
        m.add(*v).expect("the test's records do not overlap");
    }
    m.count()
}

fn new_file() -> Arc<File> {
    Arc::new(File::new(FileFlags::new(FileFlags::O_RDONLY)))
}

pub fn test_vma_file_installed_with_record() {
    test_group_start("mm: a mapping's file is installed with its record");

    // No file: the record is left as built.
    let mut bare = Vma::new(VirtAddr::new(BASE), VirtAddr::new(BASE + SEG), flags());
    bare.set_type(VmaType::FileBacked);
    VmaFile::NONE.set_on(&mut bare);
    if bare.file_fd() != -1
        || bare.file_size() != 0
        || bare.offset() != 0
        || bare.file_id() != 0
        || VmaFile::NONE.is_some()
    {
        test_fail(
            "mm: a mapping's file is installed with its record",
            "VmaFile::NONE changed the record",
        );
        return;
    }
    test_pass("mm: no file leaves the record as built");

    // A kept file: every attribute at once, the identity is the file's.
    let kept = new_file();
    let file = VmaFile {
        fd: 3,
        size: SIZE,
        offset: 0,
        file: Some(kept.clone()),
    };
    let a = mapped(BASE, &file);
    if !file.is_some()
        || a.file_fd() != 3
        || a.file_size() != SIZE
        || a.offset() != 0
        || a.file_id() == 0
        || a.file_id() != Arc::as_ptr(&kept) as usize
    {
        test_fail(
            "mm: a mapping's file is installed with its record",
            "descriptor, size, offset or file identity missing on the record",
        );
        return;
    }
    test_pass("mm: a kept file puts all four attributes on the record at once");

    // The identity survives the record's copies (fork, a split piece).
    let piece = a.slice(VirtAddr::new(BASE + PAGE_SIZE), VirtAddr::new(BASE + 2 * PAGE_SIZE));
    if piece.file_id() != a.file_id() || piece.file_fd() != 3 || piece.offset() != PAGE_SIZE {
        test_fail(
            "mm: a mapping's file is installed with its record",
            "a split piece lost its file",
        );
        return;
    }
    test_pass("mm: a split piece keeps the file identity and advances the offset");

    // Two mappings of one open file that continue each other are one
    // record; the same holds whichever comes first.
    let second = VmaFile {
        fd: 3,
        size: SIZE,
        offset: SEG,
        file: Some(kept.clone()),
    };
    let rows = [
        (
            "two mappings of one open file that continue each other are one record",
            [mapped(BASE, &file), mapped(BASE + SEG, &second)].to_vec(),
            1,
        ),
        (
            "the same, the later mapping inserted first",
            [mapped(BASE + SEG, &second), mapped(BASE, &file)].to_vec(),
            1,
        ),
        (
            "a reused descriptor number is not the same open file",
            [
                mapped(BASE, &file),
                mapped(
                    BASE + SEG,
                    &VmaFile {
                        fd: 3,
                        size: SIZE,
                        offset: SEG,
                        file: Some(new_file()),
                    },
                ),
            ]
            .to_vec(),
            2,
        ),
        (
            "a descriptor whose file is not kept merges with nothing",
            [
                mapped(BASE, &file),
                mapped(
                    BASE + SEG,
                    &VmaFile {
                        fd: 3,
                        size: SIZE,
                        offset: SEG,
                        file: None,
                    },
                ),
            ]
            .to_vec(),
            2,
        ),
        (
            "one file mapped twice at the same offset stays two records",
            [mapped(BASE, &file), mapped(BASE + SEG, &file)].to_vec(),
            2,
        ),
    ];
    for (name, records, want) in rows {
        let got = count(&records);
        if got != want {
            test_fail(name, &alloc::format!("got {} records, want {}", got, want));
            return;
        }
        test_pass(name);
    }
}
