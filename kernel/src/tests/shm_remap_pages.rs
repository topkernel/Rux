//! remap_file_pages() on a System V shared memory mapping (the reference's
//! do_remap_file_pages: the range is unmapped and the file mapped back).
//!
//! The unmap drops one attachment and destroys a segment marked for removal
//! when that was its last one; the map back then has no id to open and the
//! call fails with EIDRM. Until 2026-12-17 the call answered by the slot's
//! `deleted` flag alone, which a removal of an attached segment never sets:
//! it returned 0 for as long as the mapping lived and LTP shmctl05, which
//! repeats the call until it stops returning 0, was killed at 30 s.
//!
//! The table is driven here with the attachment count hooks the fork and the
//! exit paths use; the system call itself is covered by LTP shmctl05 (the
//! test task has no address space).

use crate::ipc::sysv_shm::{
    remap_file_pages, segment_findable, segment_state, shm_attach_vma, shm_detach_vma,
    sys_shmctl, sys_shmget,
};
use crate::ipc::util::{IPC_CREAT, IPC_RMID};
use crate::mm::page::PAGE_SIZE;

use super::{test_fail, test_group_start, test_pass};

/// A key no other user of the table is expected to hold ("SHM2").
const KEY: i32 = 0x5248_4d32;

fn check_is(name: &str, holds: bool) {
    if holds {
        test_pass(name);
    } else {
        test_fail(name, "assertion failed");
    }
}

fn make(key: i32) -> i64 {
    sys_shmget([key as u64, PAGE_SIZE as u64, (IPC_CREAT | 0o600) as u64, 0, 0, 0])
}

fn attachments(id: i32) -> Option<isize> {
    segment_state(id).map(|(_, _, n)| n)
}

pub fn test_shm_remap_pages() {
    test_group_start("ipc shm remap file pages");
    let id = make(KEY);
    if id < 0 {
        test_fail("the tests can make a segment", "shmget failed");
        return;
    }
    let id = id as i32;

    // A segment nobody removed: the unmap and the map back cancel out.
    shm_attach_vma(id);
    check_is("a live segment keeps its mapping", !remap_file_pages(id));
    check_is("its attachment count is unchanged", attachments(id) == Some(1));
    check_is("the segment is still there", segment_findable(id));

    // Removed while two attachments exist: one goes, the other keeps the
    // segment alive, so the map back succeeds.
    shm_attach_vma(id);
    check_is(
        "the removal of an attached segment is accepted",
        sys_shmctl([id as u64, IPC_RMID as u64, 0, 0, 0, 0]) == 0,
    );
    check_is(
        "a marked segment with another attachment keeps its mapping",
        !remap_file_pages(id),
    );
    check_is("both attachments are still counted", attachments(id) == Some(2));
    shm_detach_vma(id);

    // Removed, and the mapping is the last attachment: the segment goes.
    check_is(
        "the last attachment of a marked segment loses its mapping",
        remap_file_pages(id),
    );
    check_is(
        "the segment is destroyed",
        segment_state(id).is_none() && !segment_findable(id),
    );
    check_is("an id that is gone loses its mapping", remap_file_pages(id));

    // Removed with no attachment at all: the id is gone before the call.
    let lone = make(crate::ipc::util::IPC_PRIVATE);
    check_is("the tests can make a private segment", lone >= 0);
    if lone >= 0 {
        let lone = lone as i32;
        check_is(
            "the removal of an unattached segment is accepted",
            sys_shmctl([lone as u64, IPC_RMID as u64, 0, 0, 0, 0]) == 0,
        );
        check_is("the id of a segment removed unattached loses its mapping", remap_file_pages(lone));
    }
}
