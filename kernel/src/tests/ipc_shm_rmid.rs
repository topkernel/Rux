//! Removing a System V shared memory segment that is still attached.
//!
//! The reference's do_shm_rmid: a segment with attachments is only marked
//! SHM_DEST, its key becomes private, and its id stays valid — IPC_STAT and
//! new attachments keep working — until the last attachment goes away,
//! which destroys it. GTK attaches to a segment, removes its id at once
//! (so the segment dies with the client) and then hands the id to the X
//! server, which attaches to it. Until 2026-12-09 the id was hidden at
//! once here: the X server's status query on it failed and it answered
//! every GTK 4 application BadAccess at its first shared memory image.

use crate::ipc::sysv_shm::{segment_findable, segment_state, shm_attach_vma, shm_detach_vma, sys_shmctl, sys_shmget};
use crate::ipc::util::{IPC_CREAT, IPC_PRIVATE, IPC_RMID};
use crate::mm::page::PAGE_SIZE;
use super::{test_fail, test_group_start, test_pass};

/// A key no other user of the table is expected to hold ("SHM1").
const KEY: i32 = 0x5248_4d31;

const DEST: u16 = 0o1000;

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

pub fn test_ipc_shm_rmid() {
    test_group_start("ipc shm remove");
    let id = make(KEY);
    if id < 0 {
        test_fail("the tests can make a segment", "shmget failed");
        return;
    }
    let id = id as i32;

    // Removed while a process is attached.
    shm_attach_vma(id);
    check_is("the removal of an attached segment is accepted", sys_shmctl([id as u64, IPC_RMID as u64, 0, 0, 0, 0]) == 0);
    check_is("the segment is still found by its id", segment_findable(id));
    check_is("its key became private", sys_shmget([KEY as u64, PAGE_SIZE as u64, 0, 0, 0, 0]) == -2);
    check_is(
        "the key makes a new segment",
        matches!(make(KEY), n if n >= 0 && n as i32 != id),
    );
    check_is(
        "it is marked for destruction, waiting for one attachment",
        segment_state(id) == Some((IPC_PRIVATE, 0o600 | DEST, 1)),
    );
    shm_attach_vma(id);
    check_is("another attachment is accepted meanwhile", segment_state(id).map(|(_, _, n)| n) == Some(2));
    check_is("a second removal is accepted", sys_shmctl([id as u64, IPC_RMID as u64, 0, 0, 0, 0]) == 0);
    shm_detach_vma(id);
    check_is("one attachment left: the segment lives on", segment_state(id).map(|(_, _, n)| n) == Some(1));
    shm_detach_vma(id);
    check_is("the last attachment destroys the segment", segment_state(id).is_none() && !segment_findable(id));

    // Removed with no attachment.
    let lone = make(IPC_PRIVATE);
    check_is("the tests can make a private segment", lone >= 0);
    if lone >= 0 {
        let lone = lone as i32;
        check_is("the removal of an unattached segment is accepted", sys_shmctl([lone as u64, IPC_RMID as u64, 0, 0, 0, 0]) == 0);
        check_is("an unattached segment is destroyed at once", segment_state(lone).is_none());
        check_is("its id is invalid afterwards", sys_shmctl([lone as u64, IPC_RMID as u64, 0, 0, 0, 0]) == -22);
    }
}
