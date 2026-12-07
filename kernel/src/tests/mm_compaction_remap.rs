//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Compaction's remap step (tests/mm_compaction_remap.rs): the migrated
//! frame is re-installed ONLY over a leaf that holds the migration
//! marker. The unmap step puts that marker in exactly the leaves that
//! mapped the source frame, so any other leaf at the same numeric
//! address — another task's page, an empty slot — must stay untouched.
//! The marker check lives in the arch `leaf_pte_install`; this drives
//! it on the test task's own address space.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use super::{test_fail, test_group_start, test_skip};
use crate::arch::mm::mm_ops::{leaf_pte_install, leaf_pte_replace, pte_flag_bits};
use crate::syscall::memory::{sys_mmap, sys_munmap};

const PAGE: usize = 4096;

pub fn test_compaction_remap_marker_guard() {
    use crate::arch::mm::{FaultFlags, VirtAddr};

    test_group_start("mm: compaction remap installs only over a migration marker");

    let base = sys_mmap(
        [0, (2 * PAGE) as u64, 0x3, 0x22, !0u64, 0], // RW, PRIVATE|ANON
    );
    if base <= 0 || base == -1 {
        test_skip("compaction remap marker guard", "no VMA context in test");
        return;
    }
    let base = base as u64 as usize;

    let Some(mm) = crate::sched::current().and_then(|t| t.address_space_arc()) else {
        test_fail("compaction remap marker guard", "the test task has no address space");
        let _ = sys_munmap([base as u64, (2 * PAGE) as u64, 0, 0, 0, 0]);
        return;
    };
    let root = mm.root_ppn();

    // Page 0: faulted in, so its leaf is a present anonymous mapping.
    let touched = base;
    match crate::arch::mm::handle_mm_fault(&mm, VirtAddr::new(touched as u64), FaultFlags::WRITE | FaultFlags::USER) {
        crate::arch::mm::MmFaultResult::Handled
        | crate::arch::mm::MmFaultResult::Fixed
        | crate::arch::mm::MmFaultResult::AlreadyMapped => {}
        _ => {
            test_fail("compaction remap marker guard", "could not fault in the test page");
            let _ = sys_munmap([base as u64, (2 * PAGE) as u64, 0, 0, 0, 0]);
            return;
        }
    }
    let Some((ppn, bits)) = crate::sync::edges::pt_walk(root, touched as u64) else {
        test_fail("compaction remap marker guard", "the faulted page has no leaf after the fault");
        let _ = sys_munmap([base as u64, (2 * PAGE) as u64, 0, 0, 0, 0]);
        return;
    };
    let flags = pte_flag_bits(bits);

    // ---- a present leaf that is NOT a marker is left alone --------------
    crate::test_assert!(
        !leaf_pte_install(mm.as_ref(), root, touched as u64, ppn ^ 1, flags),
        "remap: refuses a present leaf that is not a migration marker"
    );
    let after = crate::sync::edges::pt_walk(root, touched as u64);
    crate::test_assert!(
        after.map_or(false, |(p, b)| p == ppn && pte_flag_bits(b) == flags),
        "remap: the refused install left frame and permission bits unchanged"
    );

    // ---- an empty (never faulted) leaf is left alone too ----------------
    let empty = base + PAGE;
    crate::test_assert!(
        !leaf_pte_install(mm.as_ref(), root, empty as u64, ppn, flags),
        "remap: refuses an empty leaf"
    );
    crate::test_assert!(
        crate::sync::edges::pt_walk(root, empty as u64).is_none(),
        "remap: the empty leaf is still empty"
    );

    // ---- over the marker the frame goes back in with its flags ----------
    crate::test_assert!(
        leaf_pte_replace(
            mm.as_ref(),
            root,
            touched as u64,
            ppn,
            crate::mm::swap::make_migration_entry(),
        ),
        "remap: the unmap step's marker replaces the mapping"
    );
    crate::test_assert!(
        leaf_pte_install(mm.as_ref(), root, touched as u64, ppn, flags),
        "remap: installs over the migration marker"
    );
    let rebuilt = crate::sync::edges::pt_walk(root, touched as u64);
    crate::test_assert!(
        rebuilt.map_or(false, |(p, b)| p == ppn && pte_flag_bits(b) == flags),
        "remap: the rebuilt leaf maps the frame with the saved permission bits"
    );
    crate::mm::flush_tlb_page_local(touched as u64);

    let _ = sys_munmap([base as u64, (2 * PAGE) as u64, 0, 0, 0, 0]);
}
