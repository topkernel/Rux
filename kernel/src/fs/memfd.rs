#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! memfd_create — an anonymous memory-backed file.
//!
//! Implementation model, the reference's: a memfd is an unlinked regular
//! file of the kernel's internal tmpfs instance (`shmem_file_setup`,
//! mm/shmem.c). The node holds the content, the inode is the tmpfs inode
//! view and the file uses the tmpfs file operations, so read, write,
//! lseek, ftruncate, fallocate and the MAP_SHARED page-cache alias of the
//! fault paths are the tmpfs ones: two shared mappings of one memfd alias
//! the same pages, a page never written reads as zero, and what a mapper
//! stores is what read(2) returns.
//!
//! The file has a dentry of its own, unhashed and without a parent (the
//! reference's `alloc_file_pseudo`), and is not in the icache. The magic
//! link of its descriptor, /proc/<pid>/fd/<n>, lands on that dentry, so
//! the file can be opened again through the path; the two descriptors
//! share the node and its seals. Until 2026-12-24 the file had no dentry
//! and that open answered EACCES (LTP memfd_create01).
//!
//! Seals (F_ADD_SEALS / F_GET_SEALS) live on the node, as the reference
//! keeps them on the shmem inode; tmpfs.rs has the checks that read them
//! (resize, mode, write, fallocate, mmap) and `seal_add`.
//!
//! History (2026-12-08): the content lived in the inode's `FileBuffer`
//! and mmap went through the private-copy fill of the generic file path,
//! so two MAP_SHARED mappings of one memfd were two private copies. libffi
//! maps its closure memory twice from one memfd (writable and executable)
//! and checks that both show the same bytes; the check failed and it
//! called abort(), so every user of a foreign-function closure died
//! (gnome-shell of Ubuntu 24.04 through GJS).

use alloc::sync::Arc;

use crate::errno;
use crate::fs::file::{File, FileFlags};
use crate::fs::inode::InodeMode;
use crate::fs::tmpfs::{self, F_ALL_SEALS, F_SEAL_EXEC, F_SEAL_SEAL};

/// memfd_create flags (UAPI).
pub const MFD_CLOEXEC: u32 = 0x0001;
pub const MFD_ALLOW_SEALING: u32 = 0x0002;
pub const MFD_HUGETLB: u32 = 0x0004;
pub const MFD_NOEXEC_SEAL: u32 = 0x0008;
pub const MFD_EXEC: u32 = 0x0010;
pub const MFD_NONBLOCK: u32 = 0x0080;

/// The longest name memfd_create accepts, in bytes (excluding the NUL).
///
/// The reference kernel's limit is NAME_MAX (255) minus the length of
/// the "memfd:" prefix it prepends to the file name
/// (kernel/mm/memfd.c: MFD_NAME_MAX_LEN = NAME_MAX - MFD_NAME_PREFIX_LEN).
pub const MFD_NAME_MAX_LEN: usize = 249;

/// The file of a memfd descriptor: an unlinked regular file of the
/// kernel's internal tmpfs instance. `memfd_create` is the only maker.
pub fn is_memfd_file(file: &File) -> bool {
    tmpfs::is_shmem_file(file)
}

/// Build the file of a memfd around `node` (the reference's
/// alloc_file_pseudo with O_RDWR and the shmem file operations): the file
/// carries a dentry of its own, unhashed and without a parent, named the
/// way the reference shows the file ("/memfd:<name> (deleted)"). The
/// magic link /proc/<pid>/fd/<n> of the descriptor jumps to it, so the
/// file can be opened again through that path. `flags` are the
/// memfd_create flags; MFD_NONBLOCK maps onto O_NONBLOCK.
fn memfd_file(node: &Arc<tmpfs::TmpfsNode>, name: &[u8], flags: u32) -> Arc<File> {
    let inode = tmpfs::tmpfs_make_inode(node);
    let mut file_flags = FileFlags::O_RDWR;
    if flags & MFD_NONBLOCK != 0 {
        file_flags |= FileFlags::O_NONBLOCK;
    }
    let dentry = Arc::new(crate::fs::dentry::Dentry::new(alloc::format!(
        "memfd:{} (deleted)",
        alloc::string::String::from_utf8_lossy(name)
    )));
    dentry.set_inode(inode.clone());
    let file = Arc::new(File::new(FileFlags::new(file_flags)));
    file.set_inode(inode);
    file.set_dentry(dentry);
    file.set_ops(&tmpfs::TMPFS_FILE_OPS);
    file
}

/// Create an anonymous memory file and install it as a new fd.
///
/// `name` is advisory: the reference shows it as "/memfd:<name>
/// (deleted)", and the dentry of the file carries that name. The registry
/// below keeps it for the diagnostic printers too. Returns the fd.
pub fn memfd_create(name: &[u8], flags: u32) -> Result<usize, i32> {
    // The reference kernel reads the name with strnlen_user() bounded by
    // MFD_NAME_MAX_LEN + 1 and rejects a longer name with EINVAL.
    if name.len() > MFD_NAME_MAX_LEN {
        return Err(-(errno::constants::EINVAL as i32));
    }

    // Flag validation. MFD_HUGETLB needs a hugetlbfs pool we do not have;
    // MFD_ALLOW_SEALING enables the F_ADD_SEALS/F_GET_SEALS interface (see
    // module docs). Unknown bits are EINVAL like the reference.
    //
    // MFD_NONBLOCK is an extension: the flag does not exist in the
    // reference UAPI (nor upstream at all), so no conformant caller can
    // pass it; it is accepted and mapped onto O_NONBLOCK rather than
    // rejected, so a caller that hardcodes the bit still gets a working
    // file. Every other accepted bit is in the reference's MFD_ALL_FLAGS.
    const KNOWN: u32 = MFD_CLOEXEC
        | MFD_ALLOW_SEALING
        | MFD_HUGETLB
        | MFD_NOEXEC_SEAL
        | MFD_EXEC
        | MFD_NONBLOCK;
    if flags & !KNOWN != 0 {
        return Err(-(errno::constants::EINVAL as i32));
    }
    // MFD_EXEC and MFD_NOEXEC_SEAL are mutually exclusive (the reference
    // kernel rejects the combination with EINVAL, kernel/mm/memfd.c:
    // "Invalid if both EXEC and NOEXEC_SEAL are set").
    if flags & MFD_EXEC != 0 && flags & MFD_NOEXEC_SEAL != 0 {
        return Err(-(errno::constants::EINVAL as i32));
    }
    if flags & MFD_HUGETLB != 0 {
        return Err(-(errno::constants::EINVAL as i32)); // no hugetlbfs backing
    }

    let node = tmpfs::shmem_file_setup(name);
    // The seal set after shmem_file_setup (memfd_create): F_SEAL_SEAL
    // unless the flags say otherwise. MFD_NOEXEC_SEAL takes the execute
    // bits off the file and seals F_SEAL_EXEC; MFD_ALLOW_SEALING only
    // clears F_SEAL_SEAL.
    let seals = if flags & MFD_NOEXEC_SEAL != 0 {
        *node.mode.lock() = InodeMode::S_IFREG | 0o666;
        F_SEAL_EXEC
    } else if flags & MFD_ALLOW_SEALING != 0 {
        0
    } else {
        F_SEAL_SEAL
    };
    node.set_seals(seals);

    let file = memfd_file(&node, name, flags);
    memfd_name_record(node.ino, name);

    // get_file_fd_install only inserts the fully initialized File into
    // the fd table.
    let fd = crate::fs::file::get_file_fd_install(Arc::clone(&file))
        .ok_or(errno::Errno::TooManyOpenFiles.as_neg_i32())?;
    if flags & MFD_CLOEXEC != 0 {
        crate::fs::set_cloexec_fd(fd, true);
    }
    Ok(fd)
}

// ============================================================================
// fcntl F_ADD_SEALS / F_GET_SEALS
// ============================================================================

/// F_GET_SEALS: the file's seal set. EINVAL for a file that is not a
/// tmpfs regular file (the reference's memfd_file_seals_ptr answers the
/// seals of a shmem or hugetlbfs file only).
pub fn get_seals(file: &File) -> Result<u32, i32> {
    tmpfs::shmem_file_node(file)
        .map(|node| node.seals())
        .ok_or(-(errno::constants::EINVAL as i32))
}

/// True when the current task has a MAP_SHARED mapping backed by `file`.
/// The reference counts the shared mappings of the inode
/// (i_mmap_writable) and fails F_ADD_SEALS(F_SEAL_WRITE) with EBUSY while
/// the count is positive (mapping_deny_writable). Only the caller's
/// address space is scanned here: a descriptor mapped in another process
/// is not seen (documented limitation; the common seal-then-share pattern
/// seals before any mapping exists).
fn has_shared_mapping(file: &File) -> bool {
    use crate::mm::vma::VmaFlags;
    let task = match crate::sched::current() {
        Some(t) => t,
        None => return false,
    };
    let aspace = match task.address_space() {
        Some(a) => a,
        None => return false,
    };
    let vma_mgr = aspace.vma_read();
    for vma in vma_mgr.iter() {
        if !vma.flags().contains(VmaFlags::SHARED) {
            continue;
        }
        if let Some(pinned) = aspace.get_vma_file(vma.start().as_usize()) {
            if core::ptr::eq(Arc::as_ptr(&pinned) as *const File, file as *const File) {
                return true;
            }
        }
    }
    false
}

/// F_ADD_SEALS: add `seals` to the file's seal set (memfd_add_seals).
pub fn add_seals(file: &File, seals: u32) -> Result<(), i32> {
    // The descriptor must be open for writing ("if (!(file->f_mode &
    // FMODE_WRITE)) return -EPERM"): a read-only descriptor cannot add
    // seals (kselftest test_share_open).
    if file.flags().is_readonly() {
        return Err(-(errno::constants::EPERM as i32));
    }
    // Unknown bits are EINVAL.
    if seals & !F_ALL_SEALS != 0 {
        return Err(-(errno::constants::EINVAL as i32));
    }
    let node = tmpfs::shmem_file_node(file).ok_or(-(errno::constants::EINVAL as i32))?;
    node.seal_add(seals, has_shared_mapping(file))
}

// ============================================================================
// Name registry (diagnostic printers)
// ============================================================================

/// memfd NAME registry. `File::path()` prints only "anon_inode:[<ino>]"
/// for these files, so the park chain's mapped libraries were unnameable;
/// record ino -> name here for the APPFD/APPMAP printers (the OH loader
/// passes the .so name). Fixed lock-free table, first 512 memfd slots of
/// the boot, hash-collision overwrite (probe-only aid).
const MEMFD_NAME_SLOTS: usize = 512;
const MEMFD_NAME_MAX: usize = 48;

struct MemfdNameSlot {
    ino: core::sync::atomic::AtomicU64,
    /// Byte-wise atomic so the static table needs no unsafe mutation.
    name: [core::sync::atomic::AtomicU8; MEMFD_NAME_MAX],
}

const MEMFD_SLOT_ZERO: MemfdNameSlot = MemfdNameSlot {
    ino: core::sync::atomic::AtomicU64::new(0),
    name: [const { core::sync::atomic::AtomicU8::new(0) }; MEMFD_NAME_MAX],
};

static MEMFD_NAMES: [MemfdNameSlot; MEMFD_NAME_SLOTS] = [MEMFD_SLOT_ZERO; MEMFD_NAME_SLOTS];

fn memfd_name_record(ino: u64, name: &[u8]) {
    use core::sync::atomic::Ordering::Relaxed;
    let n = name.len().min(MEMFD_NAME_MAX - 1);
    let slot = &MEMFD_NAMES[(ino as usize) % MEMFD_NAME_SLOTS];
    for i in 0..n {
        slot.name[i].store(name[i], Relaxed);
    }
    for i in n..MEMFD_NAME_MAX {
        slot.name[i].store(0, Relaxed);
    }
    // ino stored LAST: a reader sees either the old entry or a fully
    // written new one; a torn name is possible only under a same-slot
    // race, acceptable for a forensic printer.
    slot.ino.store(ino, core::sync::atomic::Ordering::Release);
}

/// Resolve a memfd name by inode number (the APPFD/APPMAP printers call
/// this after `File::path()` returned "anon_inode:[<ino>]").
pub fn memfd_name_by_ino(ino: u64) -> Option<&'static str> {
    use core::sync::atomic::Ordering::Relaxed;
    let slot = &MEMFD_NAMES[(ino as usize) % MEMFD_NAME_SLOTS];
    if slot.ino.load(core::sync::atomic::Ordering::Acquire) != ino {
        return None;
    }
    // Leak-free static read: build the name in a shared scratch buffer is
    // racy; instead return a reference into a per-call leaked String via
    // Box::leak — probe printers run a handful of times per boot.
    let mut end = 0usize;
    for i in 0..MEMFD_NAME_MAX {
        if slot.name[i].load(Relaxed) == 0 {
            end = i;
            break;
        }
    }
    if end == 0 {
        end = MEMFD_NAME_MAX;
    }
    let bytes: alloc::vec::Vec<u8> = (0..end).map(|i| slot.name[i].load(Relaxed)).collect();
    let s = alloc::string::String::from_utf8(bytes).ok()?;
    Some(alloc::boxed::Box::leak(s.into_boxed_str()))
}
