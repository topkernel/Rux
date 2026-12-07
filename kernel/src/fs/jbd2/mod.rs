//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! JBD2 (Journal Block Device 2) implementation
//!
//! JBD2 journaling layer
//!
//! The JBD2 layer provides journaling for block devices. It is used by
//! ext4 filesystem for data integrity and crash recovery.

pub mod types;
pub mod journal;
pub mod transaction;
pub mod commit;
pub mod kjournald;
pub mod recovery;
pub mod checkpoint;
pub mod revoke;

// Re-export main types
pub use types::*;
pub use journal::{
    Journal, Handle, Transaction, TransactionState,
    Jbd2Inode, JournalHead, BufferHead, ListHead,
    Jbd2RevokeTable, Jbd2RevokeRecord,
    TransactionStats, TransactionRunStats, TransactionChpStats,
    Tid,
    // Constants
    JBD2_ABORT, JBD2_ACK_ERR, JBD2_FLUSHED, JBD2_LOADED,
    JBD2_UPDATE_SYNC, JBD2_SYNC, JBD2_BROKEN,
    BJ_None, BJ_SyncData, BJ_Metadata, BJ_Forget, BJ_IO,
    BJ_Shadow, BJ_LogCtl, BJ_Reserved, BJ_Locked,
    JI_COMMIT_RUNNING, JI_WRITE_DATA, JI_WAIT_DATA,
    // Functions
    journal_start, journal_stop, journal_extend,
};
pub use transaction::{
    jbd2_journal_start, jbd2_journal_stop, jbd2_journal_extend,
    jbd2_journal_get_write_access, jbd2_journal_get_create_access,
    jbd2_journal_dirty_metadata, jbd2_journal_forget,
    is_handle_aborted, new_handle,
};
pub use recovery::jbd2_journal_recover;
pub use revoke::{jbd2_journal_revoke, jbd2_journal_test_revoke};

// Repatriated from the audited fs edges file (unsafe-home2): the per-task
// journal-handle cell family (INV-EXT4-JHANDLE-1) is fully safe - every
// arm crosses the verified safe borrow_task/borrow_task_mut edges and
// touches only the calling task's own cell. Bodies verbatim.


/// INV-EXT4-JHANDLE-1 (consolidated): the per-task journal-handle cell
/// family. sched::current() returns the RUNNING task's pointer; the
/// handle pointer is stored by the SAME task that created the
/// transaction, lives on that task's stack for the enclosing ext4 op,
/// and the set/clear/get rows all run task-local — no cross-task
/// aliasing exists by construction.
pub(crate) fn jbd2_handle_set(handle: *mut crate::fs::jbd2::Handle) {
    if let Some(task) = crate::sched::current() {
        // SAFETY: INV-EXT4-JHANDLE-1 (same-task cell write).
        crate::process::edges::borrow_task_mut(task).journal_handle.set(handle);
    }
}


/// The clear twin of [`jbd2_handle_set`] (INV-EXT4-JHANDLE-1).
pub(crate) fn jbd2_handle_clear() {
    if let Some(task) = crate::sched::current() {
        // SAFETY: INV-EXT4-JHANDLE-1.
        crate::process::edges::borrow_task_mut(task).journal_handle.set(core::ptr::null_mut());
    }
}


/// The get twin of [`jbd2_handle_set`] (INV-EXT4-JHANDLE-1).
pub(crate) fn jbd2_handle_get() -> Option<*mut crate::fs::jbd2::Handle> {
    let task = crate::sched::current()?;
    // SAFETY: INV-EXT4-JHANDLE-1.
    let ptr = crate::process::edges::borrow_task(task).journal_handle.get();
    if ptr.is_null() { None } else { Some(ptr) }
}
