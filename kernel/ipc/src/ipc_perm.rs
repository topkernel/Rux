//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The ipc perm/id registry's MOVABLE surface (p23-shrink-ipc): the SysV
//! IPC UAPI flag/command constants, the clock helper and the registry
//! bound the sysctl row consults. The substrate these drive (IpcPermUapi,
//! KernIpcPerm, IpcIds and their impl blocks) and the anchored helpers
//! (IPC_CREAT/IPC_EXCL, ipc_build_id/ipc_id_to_index/ipc_id_seq,
//! ipc_check_permissions, caller_ipc_ns_inum, the IpcObject trait) stay
//! framework-side in rux::ipc::{types, hotpath}.

use rux::ipc::types::IPC_IDS_MAX;

// IPC_NOWAIT .. O_CLOEXEC_MQ (matching Linux UAPI)
pub const IPC_NOWAIT: i32 = 0o4000;

/// IPC_RMID: Remove identifier
pub const IPC_RMID: i32 = 0;
/// IPC_SET: Set options
pub const IPC_SET: i32 = 1;
/// IPC_STAT: Get options
pub const IPC_STAT: i32 = 2;
/// IPC_INFO: See ipc info
pub const IPC_INFO: i32 = 3;

// Semaphore control commands
pub const GETPID: i32 = 11;
pub const GETVAL: i32 = 12;
pub const GETALL: i32 = 13;
pub const GETNCNT: i32 = 14;
pub const GETZCNT: i32 = 15;
pub const SETVAL: i32 = 16;
pub const SETALL: i32 = 17;

// Semaphore operation flags
pub const SEM_UNDO: u16 = 0x1000;

// Message queue flags
pub const MSG_NOERROR: i32 = 0o10000;
pub const MSG_EXCEPT: i32 = 0o20000;
pub const MSG_COPY: i32 = 0o40000;

// Shared memory flags
pub const SHM_RDONLY: i32 = 0o10000;
pub const SHM_RND: i32 = 0o20000;
pub const SHM_REMAP: i32 = 0o40000;
pub const SHM_EXEC: i32 = 0o100000;

// POSIX MQ open flags
pub const O_CREAT_MQ: i32 = 0o100;
pub const O_EXCL_MQ: i32 = 0o200;
pub const O_NONBLOCK_MQ: i32 = 0o4000; // Linux O_NONBLOCK (was 0o400 = O_NOCTTY — never matched the userspace flag)
pub const O_CLOEXEC_MQ: i32 = 0o2000000;

/// Helper to get current jiffies-based time for IPC timestamps.
/// Returns time in seconds since boot.
pub fn ipc_current_time() -> i64 {
    // IPC timestamps are CLOCK_REALTIME seconds — the SAME source
    // sys_clock_gettime reports. The old jiffies/HZ variant returned
    // seconds-since-boot (epoch-mismatched vs userspace clock_gettime,
    // LTP msgctl01) and the jiffies+epoch hybrid still drifted seconds
    // against the CLINT-based wall clock within one test (msgctl01 ctime
    // 4s stale, msgrcv01 rtime 3s stale) — use wall_secs() so both
    // clocks tick from the same counter.
    crate::drivers::hotpath::wall_secs() as i64
}

/// The registry bound the /proc/sys/kernel/shmmni clamp consults
/// (IpcHooks row; the framework sysctl cannot name the service const).
pub fn ipc_ids_max() -> u64 {
    IPC_IDS_MAX as u64
}
