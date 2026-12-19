//! The records of a loadable segment of an exec image: the pages that
//! hold its file data are a file record, the rest an anonymous one.
//!
//! Regression (probe textdontneed, 2026-12-19): a program that dropped
//! a page of its own text with madvise(MADV_DONTNEED) got a zero page
//! back. The segment was one file record over its whole size, and the
//! fault paths read a file record only through a descriptor number,
//! which an exec image does not carry, so both parts of the segment
//! came back as zeros: initialized data read as zeros. The reference
//! maps the two parts separately (`elf_map` and `set_brk`), and a fault
//! reads each from where its record says it lives.
//!
//! The records are added to a real address space that is never loaded
//! into a CPU; what is checked is the record tree it ends with.

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::arch::mm::mm_ops::create_user_address_space;
use crate::mm::mm_struct::MmStruct;
use crate::mm::page::{PAGE_SIZE, VirtAddr};
use crate::mm::vma::{VmaFlags, VmaOrigin, VmaType};
use crate::process::exec::add_segment_records;

const GROUP: &str = "exec segment records";
/// 8 GiB: user space on every architecture, above every cloned low
/// identity or device subtree.
const BASE: u64 = 0x2_0000_0000;
/// One segment per slot of this size.
const SLOT: u64 = 64 << 20;
const FILE_LEN: u64 = 0x7000;

pub fn test_exec_segments() {
    test_group_start(GROUP);

    let Some(root_ppn) = create_user_address_space() else {
        test_skip(GROUP, "no address-space allocator in test context");
        return;
    };
    // The tree has an owner from here: its drop releases it.
    let mm = MmStruct::new_user(root_ppn);
    let flags = VmaFlags::from_bits(VmaFlags::READ | VmaFlags::WRITE | VmaFlags::PRIVATE);

    // A record is (first page, page after the last, is the file part),
    // counted from the slot's start. `start`, `filesz` and `memsz` are
    // bytes.
    struct Case {
        name: &'static str,
        start: u64,
        filesz: u64,
        memsz: u64,
        file_offset: u64,
        records: &'static [(u64, u64, bool)],
    }
    let cases = [
        // The segment starts inside page 1; the file data ends inside
        // page 3, the segment inside page 6.
        Case {
            name: "file data and a zero tail",
            start: 0x1234,
            filesz: 0x2a00,
            memsz: 0x5b00,
            file_offset: 0x5000,
            records: &[(1, 4, true), (4, 7, false)],
        },
        // The segment starts inside page 2 and its file data ends
        // exactly at a page boundary: no zero tail.
        Case {
            name: "file data only",
            start: 0x2345,
            filesz: 0x2bbb,
            memsz: 0x2bbb,
            file_offset: 0x7000,
            records: &[(2, 5, true)],
        },
        Case {
            name: "file data ending at a page boundary",
            start: 0x100,
            filesz: 0x3f00,
            memsz: 0x5000,
            file_offset: 0x300,
            records: &[(0, 4, true), (4, 6, false)],
        },
        // Nothing to read: no file record at all.
        Case {
            name: "no file data, page-aligned",
            start: 0,
            filesz: 0,
            memsz: 0x3000,
            file_offset: 0x400,
            records: &[(0, 3, false)],
        },
        // `elf_map` sizes the file mapping as the file data plus the
        // offset of the segment inside its first page: one page here.
        Case {
            name: "no file data, inside a page",
            start: 0x800,
            filesz: 0,
            memsz: 0x2800,
            file_offset: 0x400,
            records: &[(0, 1, true), (1, 3, false)],
        },
    ];

    let mut all_good = true;
    let mut pages_before = mm.total_vm();
    for (i, case) in cases.iter().enumerate() {
        let slot = BASE + i as u64 * SLOT;
        let page = |n: u64| slot + n * PAGE_SIZE as u64;
        {
            let mut vma_mgr = mm.vma_write();
            add_segment_records(
                &mut vma_mgr,
                &mm,
                slot + case.start,
                case.filesz,
                case.memsz,
                case.file_offset,
                None,
                FILE_LEN,
                flags,
            );
        }
        let pages_added = mm.total_vm() - pages_before;
        pages_before = mm.total_vm();
        let vma_mgr = mm.vma_read();
        let in_slot = |v: &&crate::mm::vma::Vma| {
            let start = v.start().as_usize() as u64;
            start >= slot && start < slot + SLOT
        };
        let count = vma_mgr.iter().filter(in_slot).count();
        let pages: u64 = case.records.iter().map(|&(a, b, _)| b - a).sum();
        let mut bad = "";
        if count != case.records.len() {
            bad = "wrong number of records";
        } else if pages_added != pages {
            bad = "pages charged to the image";
        }
        for &(first, last, is_file) in case.records {
            if !bad.is_empty() {
                break;
            }
            let vma = vma_mgr.find(VirtAddr::new(((page(first) + page(last)) / 2) as usize));
            let Some(vma) = vma else {
                bad = "no record over the segment";
                break;
            };
            let file_part = vma.vma_type() == VmaType::FileBacked;
            let backing = if is_file {
                vma.offset() as u64 == case.file_offset && vma.file_size() == FILE_LEN
            } else {
                true
            };
            if vma.start().as_usize() as u64 != page(first)
                || vma.end().as_usize() as u64 != page(last)
                || file_part != is_file
                || vma.flags() != flags
                || vma.file_fd() != -1
                || vma.origin().bits() != VmaOrigin::EXEC
                || !backing
            {
                bad = "record range, type, protection or offset";
                break;
            }
        }
        if bad.is_empty() {
            test_pass(case.name);
        } else {
            all_good = false;
            test_fail(case.name, &alloc::format!("{}: {}", case.name, bad));
        }
    }
    drop(mm);
    if all_good {
        test_pass("the record tree of five segments is as declared");
    }
}
