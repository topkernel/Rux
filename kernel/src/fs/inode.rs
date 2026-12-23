//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! Index Node (Inode) Management
//!
//!
//! Core concepts:
//! - `struct inode`: Index node, represents an object in the filesystem
//! - `struct super_block`: Superblock, represents a filesystem
//! - `struct inode_operations`: Inode operation function pointers

// (INV-INODE-STATDEV-1: the stat-dev registry family — the per-fs
// anonymous device numbers live in a locked map (stat_dev_for_fs
// rows); update_cached_mode's volatile store is the advisory-field
// discipline (same shape as INV-EXT4-ATIME).)
#![forbid(unsafe_code)]
use alloc::sync::Arc;
use crate::errno::Errno;
use crate::sync::spinlock::Spinlock;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};
use crate::fs::buffer::FileBuffer;

/// Inode number type
pub type Ino = u64;

/// Setattr attribute types
pub mod setattr_attr {
    pub const ATTR_MODE: u32 = 1;
    pub const ATTR_UID: u32 = 2;
    pub const ATTR_GID: u32 = 3;
    pub const ATTR_SIZE: u32 = 4;
    pub const ATTR_UID_GID: u32 = 5; // set both uid and gid at once
    /// Access time (seconds) — utimensat support (review 5.5)
    pub const ATTR_ATIME: u32 = 6;
    /// Modification time (seconds) — utimensat support (review 5.5)
    pub const ATTR_MTIME: u32 = 7;
}

/// Directory entry file type constants (DT_*)
pub mod file_type {
    pub const DT_UNKNOWN: u8 = 0;
    pub const DT_FIFO: u8 = 1;
    pub const DT_CHR: u8 = 2;
    pub const DT_DIR: u8 = 4;
    pub const DT_BLK: u8 = 6;
    pub const DT_REG: u8 = 8;
    pub const DT_LNK: u8 = 10;
    pub const DT_SOCK: u8 = 12;
    pub const DT_WHT: u8 = 14;
}

/// Unified directory entry returned by inode.ops.readdir.
/// All filesystems convert their internal entry types to this.
pub struct VfsDirEntry {
    /// Inode number
    pub ino: u64,
    /// Entry name (UTF-8, no NUL terminator)
    pub name: alloc::vec::Vec<u8>,
    /// File type (DT_REG, DT_DIR, DT_CHR, DT_LNK, etc.)
    pub file_type: u8,
}

/// chattr/lsattr file flags (linux/fs.h FS_*_FL). Bit values are shared
/// with the ext4 on-disk i_flags encoding.
#[allow(dead_code)]
pub const FS_SECRM_FL: u32 = 0x0000_0001;
#[allow(dead_code)]
pub const FS_UNRM_FL: u32 = 0x0000_0002;
#[allow(dead_code)]
pub const FS_COMPR_FL: u32 = 0x0000_0004;
#[allow(dead_code)]
pub const FS_SYNC_FL: u32 = 0x0000_0008;
#[allow(dead_code)]
pub const FS_IMMUTABLE_FL: u32 = 0x0000_0010;
#[allow(dead_code)]
pub const FS_APPEND_FL: u32 = 0x0000_0020;
#[allow(dead_code)]
pub const FS_NODUMP_FL: u32 = 0x0000_0040;
#[allow(dead_code)]
pub const FS_NOATIME_FL: u32 = 0x0000_0080;
#[allow(dead_code)]
pub const FS_NOCOW_FL: u32 = 0x0080_0000;
/// Bits userland may see through FS_IOC_GETFLAGS.
pub const FS_FL_USER_VISIBLE: u32 = 0x0003_DFFF;
/// Bits userland may change through FS_IOC_SETFLAGS.
pub const FS_FL_USER_MODIFIABLE: u32 = 0x0003_80FF;

/// Inode mode (file type and permissions)
///
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq)]
pub struct InodeMode(u32);

impl InodeMode {
    /// File type mask
    pub const S_IFMT: u32 = 0o0170000;

    /// Regular file
    pub const S_IFREG: u32 = 0o0100000;
    /// Directory
    pub const S_IFDIR: u32 = 0o0040000;
    /// Character device
    pub const S_IFCHR: u32 = 0o0020000;
    /// Block device
    pub const S_IFBLK: u32 = 0o0060000;
    /// FIFO (named pipe)
    pub const S_IFIFO: u32 = 0o0010000;
    /// Symbolic link
    pub const S_IFLNK: u32 = 0o0120000;
    /// Socket
    pub const S_IFSOCK: u32 = 0o0140000;

    /// Permission bits
    pub const S_IRWXU: u32 = 0o0700;  // User permissions
    pub const S_IRUSR: u32 = 0o0400;  // User read
    pub const S_IWUSR: u32 = 0o0200;  // User write
    pub const S_IXUSR: u32 = 0o0100;  // User execute
    pub const S_IRWXG: u32 = 0o0070;  // Group permissions
    pub const S_IRGRP: u32 = 0o0040;  // Group read
    pub const S_IWGRP: u32 = 0o0020;  // Group write
    pub const S_IXGRP: u32 = 0o0010;  // Group execute
    pub const S_IRWXO: u32 = 0o0007;  // Others permissions
    pub const S_IROTH: u32 = 0o0004;  // Others read
    pub const S_IWOTH: u32 = 0o0002;  // Others write
    pub const S_IXOTH: u32 = 0o0001;  // Others execute

    pub fn new(mode: u32) -> Self {
        Self(mode)
    }

    pub fn is_regular_file(&self) -> bool {
        (self.0 & Self::S_IFMT) == Self::S_IFREG
    }

    pub fn is_directory(&self) -> bool {
        (self.0 & Self::S_IFMT) == Self::S_IFDIR
    }

    pub fn is_char_device(&self) -> bool {
        (self.0 & Self::S_IFMT) == Self::S_IFCHR
    }

    pub fn is_block_device(&self) -> bool {
        (self.0 & Self::S_IFMT) == Self::S_IFBLK
    }

    pub fn is_fifo(&self) -> bool {
        (self.0 & Self::S_IFMT) == Self::S_IFIFO
    }

    pub fn is_symlink(&self) -> bool {
        (self.0 & Self::S_IFMT) == Self::S_IFLNK
    }

    pub fn is_socket(&self) -> bool {
        (self.0 & Self::S_IFMT) == Self::S_IFSOCK
    }

    pub fn bits(&self) -> u32 {
        self.0
    }
}

/// Inode operation function pointer table
///
/// All operations take:
/// - `dir`: Parent directory inode (for create/unlink/mkdir/rmdir)
/// - `name`: Entry name
/// - Additional parameters as needed
///
/// Returns:
/// - 0 on success
/// - Negative errno on failure
#[repr(C)]
pub struct INodeOps {
    // ==================== Directory Operations ====================

    /// Lookup entry in directory
    /// Returns inode number if found, or error
    pub lookup: Option<fn(&Inode, &[u8]) -> Result<Ino, Errno>>,

    /// Create regular file
    pub create: Option<fn(&Inode, &[u8], InodeMode) -> Result<Arc<Inode>, Errno>>,

    /// Create hard link
    /// Arguments: (dir, name, target_inode)
    pub link: Option<fn(&Inode, &[u8], &Inode) -> i32>,

    /// Remove directory entry (unlink file)
    pub unlink: Option<fn(&Inode, &[u8]) -> i32>,

    /// Create symbolic link
    /// Arguments: (dir, name, target_path)
    pub symlink: Option<fn(&Inode, &[u8], &[u8]) -> Result<Arc<Inode>, Errno>>,

    /// Create directory
    pub mkdir: Option<fn(&Inode, &[u8], InodeMode) -> Result<Arc<Inode>, Errno>>,

    /// Remove empty directory
    pub rmdir: Option<fn(&Inode, &[u8]) -> i32>,

    /// Create device node (mknod)
    pub mknod: Option<fn(&Inode, &[u8], InodeMode, u64) -> Result<Arc<Inode>, Errno>>,

    /// Rename file/directory
    /// Arguments: (old_dir, old_name, new_dir, new_name)
    pub rename: Option<fn(&Inode, &[u8], &Inode, &[u8]) -> i32>,

    // ==================== Symlink Operations ====================

    /// Read symbolic link target
    /// Returns number of bytes written to buffer, or negative errno
    pub readlink: Option<fn(&Inode, &mut [u8]) -> isize>,

    // ==================== File Operations (delegated) ====================

    /// Get file operations for this inode
    /// This allows inode-specific file operations
    pub get_file_ops: Option<fn(&Inode) -> Option<&'static crate::fs::file::FileOps>>,

    /// List directory entries.
    /// Returns a vector of VfsDirEntry on success, None if not a directory / error.
    pub readdir: Option<fn(&Inode) -> Option<alloc::vec::Vec<VfsDirEntry>>>,

    /// Incremental directory read — the reference kernel's ext4_readdir
    /// shape (getdents lane, 2026-11-17). Fills `buf` with packed
    /// linux_dirent64 records (d_ino u64 / d_off u64 / d_reclen u16 /
    /// d_type u8 / name / NUL / zero pad to 8) starting at directory
    /// BYTE offset `pos`, and returns `(bytes_filled, next_pos)`.
    ///
    /// Contract:
    /// - `next_pos` is the byte offset of the first entry NOT emitted
    ///   (the resume point; getdents64 stores it as the file position,
    ///   and each record's d_off names it — telldir/seekdir round-trip
    ///   through lseek with no conversion).
    /// - Zero bytes filled means EOF (pos at/after the directory size,
    ///   or nothing emittable remains). Err(EINVAL) when the buffer is
    ///   too small for even one entry but emittable entries remain.
    /// - The op writes EVERY byte of [0..bytes_filled) — pad bytes
    ///   included — so the syscall layer may copy exactly that prefix
    ///   to userspace without a pre-zeroing pass.
    /// - The op may sleep (block I/O); callers hold no spinlocks.
    ///
    /// A filesystem providing this op serves getdents64 WITHOUT
    /// whole-directory materialization (no Vec<VfsDirEntry>, no
    /// per-name heap allocation) and bypasses the per-open DirentCache
    /// snapshot: each call reads only the directory blocks that cover
    /// [pos, pos + buf.len()), exactly like the reference's
    /// block-at-a-time filldir loop. `readdir` above stays as the
    /// Vec-returning fallback for callers that want whole listings.
    pub readdir_fill:
        Option<fn(&Inode, pos: u64, buf: &mut [u8]) -> Result<(usize, u64), i32>>,

    /// F4 route-4 (getdents64 cache): whether this filesystem's
    /// directory listings may be cached across getdents64 calls on one
    /// open file description. True is ONLY safe for filesystems whose
    /// directory content changes exclusively through the INodeOps
    /// mutation entry points above (create/link/unlink/symlink/mkdir/
    /// rmdir/mknod/rename) — every successful dispatch bumps the global
    /// VFS directory epoch (vfs::VFS_DIR_EPOCH), and the cache re-checks
    /// that epoch, so any mutation invalidates every cached listing.
    /// Dynamic filesystems whose content changes WITHOUT a mutation op
    /// (procfs: process spawn/exit; devfs: device registration; sysfs/
    /// debugfs/cgroupfs/selinuxfs: live state) MUST set false.
    pub readdir_cacheable: bool,

    /// Called when a file is opened. Allows FS to set up file.private_data.
    /// Returns 0 on success, negative errno on failure.
    pub open: Option<fn(&Inode, &crate::fs::File) -> i32>,

    // ==================== Permission Operations ====================

    /// Check permission
    /// Returns 0 if allowed, negative errno if denied
    pub permission: Option<fn(&Inode, u32) -> i32>,

    // ==================== Attribute Operations ====================

    /// Get attributes (stat)
    /// Returns 0 on success, fills in stat structure
    pub getattr: Option<fn(&Inode, &mut crate::fs::Stat) -> i32>,

    /// Set attributes
    /// attr: ATTR_MODE (1), ATTR_UID (2), ATTR_GID (3), ATTR_SIZE (4), ATTR_UID_GID (5)
    /// arg1/arg2: attribute-specific values
    pub setattr: Option<fn(&Inode, u32, u64, u64) -> i32>,

    // ==================== Inode Instantiation ====================

    /// Instantiate a VFS Inode from (parent_inode, name, child_ino).
    /// Called by dentry-based path_lookup after op_lookup returns the inode number.
    /// Each filesystem implements this to create a fully populated VFS Inode.
    pub iget: Option<fn(&Inode, &[u8], Ino) -> Result<Arc<Inode>, Errno>>,

    // ==================== Inode Lifecycle ====================

    /// Called when an inode is about to be freed (refcount drops to zero).
    /// Use this to reclaim private_data (e.g., Arc::from_raw for leaked Arcs).
    pub destroy_inode: Option<fn(&mut Inode)>,
}

/// INV-VFSOPS-1 (unsafe-slim rounds 3-4): every dispatch through an
/// INodeOps fn-pointer slot goes through one of the `call_*` methods
/// below (plus the `op_*` conveniences) — one place per op to read.
/// UNSAFE-SLIM L4 (2026-11-20): the pointer types are now SAFE `fn`
/// pointers, matching the FileOps precedent — every slot signature
/// carries only safe parameter types (`&Inode`, `&[u8]`, scalars,
/// `Result`), so no unsafe contract remains at the dispatch boundary.
/// The callee contract is "VFS callback with safe parameter types":
/// tables are built once at filesystem registration from in-tree
/// callbacks, the `&Inode` receiver is the shared Arc the caller
/// already holds, and every other argument is a plain
/// reference/scalar. Implementations that need raw access (ext4's
/// block edges, per-FS private_data views) keep narrow inner audited
/// blocks at their own bottoms — see fs/unsafe.rs.
/// `None` slots are mapped to the caller's
/// `unsupported` errno so each call site keeps its LTP-observed error
/// precedence (mkdir-family sites answer EROFS, mknod EOPNOTSUPP,
/// create EACCES — these differ on purpose).
impl INodeOps {
    #[inline]
    pub fn call_lookup(
        &self,
        dir: &Inode,
        name: &[u8],
        unsupported: Result<Ino, Errno>,
    ) -> Result<Ino, Errno> {
        match self.lookup {
            Some(f) => f(dir, name),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_create(
        &self,
        dir: &Inode,
        name: &[u8],
        mode: InodeMode,
        unsupported: Result<Arc<Inode>, Errno>,
    ) -> Result<Arc<Inode>, Errno> {
        match self.create {
            Some(f) => f(dir, name, mode),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_link(&self, dir: &Inode, name: &[u8], target: &Inode, unsupported: i32) -> i32 {
        match self.link {
            Some(f) => f(dir, name, target),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_unlink(&self, dir: &Inode, name: &[u8], unsupported: i32) -> i32 {
        match self.unlink {
            Some(f) => f(dir, name),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_symlink(
        &self,
        dir: &Inode,
        name: &[u8],
        target: &[u8],
        unsupported: Result<Arc<Inode>, Errno>,
    ) -> Result<Arc<Inode>, Errno> {
        match self.symlink {
            Some(f) => f(dir, name, target),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_mkdir(
        &self,
        dir: &Inode,
        name: &[u8],
        mode: InodeMode,
        unsupported: Result<Arc<Inode>, Errno>,
    ) -> Result<Arc<Inode>, Errno> {
        match self.mkdir {
            Some(f) => f(dir, name, mode),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_rmdir(&self, dir: &Inode, name: &[u8], unsupported: i32) -> i32 {
        match self.rmdir {
            Some(f) => f(dir, name),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_mknod(
        &self,
        dir: &Inode,
        name: &[u8],
        mode: InodeMode,
        dev: u64,
        unsupported: Result<Arc<Inode>, Errno>,
    ) -> Result<Arc<Inode>, Errno> {
        match self.mknod {
            Some(f) => f(dir, name, mode, dev),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_rename(
        &self,
        old_dir: &Inode,
        old_name: &[u8],
        new_dir: &Inode,
        new_name: &[u8],
        unsupported: i32,
    ) -> i32 {
        match self.rename {
            Some(f) => f(old_dir, old_name, new_dir, new_name),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_readlink(&self, inode: &Inode, buf: &mut [u8], unsupported: isize) -> isize {
        match self.readlink {
            Some(f) => f(inode, buf),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_get_file_ops(
        &self,
        inode: &Inode,
    ) -> Option<&'static crate::fs::file::FileOps> {
        // get_file_ops has no "unsupported errno" — every site treats
        // both None layers identically (keep the existing ops / skip).
        match self.get_file_ops {
            Some(f) => f(inode),
            None => None,
        }
    }

    #[inline]
    pub fn call_readdir(
        &self,
        dir: &Inode,
    ) -> Option<alloc::vec::Vec<VfsDirEntry>> {
        match self.readdir {
            Some(f) => f(dir),
            None => None,
        }
    }

    #[inline]
    pub fn call_readdir_fill(
        &self,
        dir: &Inode,
        pos: u64,
        buf: &mut [u8],
    ) -> Option<Result<(usize, u64), i32>> {
        match self.readdir_fill {
            Some(f) => Some(f(dir, pos, buf)),
            None => None,
        }
    }

    #[inline]
    pub fn call_open(&self, inode: &Inode, file: &crate::fs::File, unsupported: i32) -> i32 {
        match self.open {
            Some(f) => f(inode, file),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_permission(&self, inode: &Inode, mask: u32, unsupported: i32) -> i32 {
        match self.permission {
            Some(f) => f(inode, mask),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_getattr(&self, inode: &Inode, stat: &mut crate::fs::Stat, unsupported: i32) -> i32 {
        match self.getattr {
            Some(f) => f(inode, stat),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_setattr(
        &self,
        inode: &Inode,
        attr: u32,
        arg1: u64,
        arg2: u64,
        unsupported: i32,
    ) -> i32 {
        match self.setattr {
            Some(f) => f(inode, attr, arg1, arg2),
            None => unsupported,
        }
    }

    #[inline]
    pub fn call_iget(
        &self,
        parent: &Inode,
        name: &[u8],
        ino: Ino,
        unsupported: Result<Arc<Inode>, Errno>,
    ) -> Result<Arc<Inode>, Errno> {
        match self.iget {
            Some(f) => f(parent, name, ino),
            None => unsupported,
        }
    }

    /// Dispatch destroy_inode (used by Inode::drop). Returns true when a
    /// hook ran.
    #[inline]
    pub fn call_destroy_inode(&self, inode: &mut Inode) -> bool {
        match self.destroy_inode {
            Some(f) => {
                f(inode);
                true
            }
            None => false,
        }
    }
}

/// Inode state
///
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum InodeState {
    /// Newly allocated inode
    INew = 0,
    /// Inode exists
    IExisting = 1,
    /// The last link of the inode went away (vfs_unlink): its
    /// filesystem frees the on-disk state once the last reference lets
    /// go. The reference's `i_nlink == 0`, read by its evict path.
    IDying = 2,
}

/// Index node
///
/// Each inode represents an object (file, directory, symlink, etc.) in a filesystem.
/// Inodes are cached in the inode cache (icache) and can be shared.
/// Filesystem identity tags for the inode cache: entries from different
/// filesystems must never collide on (ino, fs_id) — rootfs/procfs/devfs all
/// use small inode numbers that would otherwise alias each other
/// (review VFS-H8). ext4 uses its instance pointer, which never equals
/// these small constants.
pub const FS_ID_ROOTFS: u64 = 0x525F_4653_0001;
pub const FS_ID_PROCFS: u64 = 0x5052_4F43_0002;
pub const FS_ID_DEVFS: u64 = 0x4445_5646_0003;
/// cgroup2 (unified cgroup hierarchy) — "CGRP"
pub const FS_ID_CGROUPFS: u64 = 0x4347_5250_0004;
/// selinuxfs — "SLNX"
pub const FS_ID_SELINUXFS: u64 = 0x534C_4E58_0005;

// ============================================================================
// Anonymous device numbers (stat st_dev / statfs f_fsid source)
//
// Linux semantics: every filesystem INSTANCE (superblock) carries an
// s_dev, allocated from a global counter for anonymous filesystems
// (get_anon_bdev: MKDEV(0, n)) — each tmpfs/proc/mqueue mount gets a
// distinct number, bind/MS_MOVE mounts share the source's number, and
// stat(2) reports it as st_dev for every inode under the mount.
// Userspace depends on it: systemd/libmount's is-mounted check compares
// st_dev against the parent directory (equal → not mounted); with st_dev
// 0 everywhere every mountpoint looks unmounted (ub2404 dev-mqueue.mount
// chase). Rux maps each icache fs_id (the per-instance identity —
// tmpfs instances, ext4 instance pointers, the pseudo-fs constants) to
// one anonymous 0:n device, first-come-first-served.
//
// Readers are lock-free (Acquire snapshot load); the writer (first stat
// after a new fs_id appears) rebuilds + republishes under the write
// lock. Retired snapshots leak: mounts per boot are tens, each map a
// few hundred bytes — bounded, and freeing would race lock-free readers.
// ============================================================================

struct AnonDevMap(alloc::collections::BTreeMap<u64, crate::fs::dev_t::DevNo>);

static ANON_DEV_NEXT: AtomicU32 = AtomicU32::new(1);
static ANON_DEV_MAP: core::sync::atomic::AtomicPtr<AnonDevMap> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
static ANON_DEV_WRITE: Spinlock<()> = Spinlock::new(());

/// The stat device (Linux s_dev) of a filesystem instance: kernel dev_t
/// shape (DevNo, typically major 0 = UNNAMED_MAJOR, minor from the
/// global counter). Deterministic per fs_id for the whole boot.
pub fn stat_dev_for_fs(fs_id: u64) -> crate::fs::dev_t::DevNo {
    // Fast path: immutable published snapshot.
    let p = ANON_DEV_MAP.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: snapshots are immutable once published; the pointer is
        // only ever replaced (never freed), so this reference stays valid.
        if let Some(&d) = crate::fs::edges::raw_ref(p).0.get(&fs_id) {
            return d;
        }
    }
    let _guard = ANON_DEV_WRITE.lock();
    // Re-check under the write lock (another CPU may have just published).
    let p = ANON_DEV_MAP.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: see above.
        if let Some(&d) = crate::fs::edges::raw_ref(p).0.get(&fs_id) {
            return d;
        }
    }
    let dev = crate::fs::dev_t::DevNo::new(0, ANON_DEV_NEXT.fetch_add(1, Ordering::Relaxed));
    let mut next = alloc::collections::BTreeMap::new();
    if !p.is_null() {
        // SAFETY: see above; clone under the write lock.
        next.clone_from(&crate::fs::edges::raw_ref(p).0);
    }
    next.insert(fs_id, dev);
    let fresh = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(AnonDevMap(next)));
    ANON_DEV_MAP.store(fresh, Ordering::Release);
    dev
}

/// stat(2) st_dev of a filesystem instance: the USERSPACE dev_t encoding
/// (new_encode_dev layout — what struct stat carries and glibc
/// major()/minor() decode). Non-zero, distinct per instance, identical
/// for every inode of the instance (bind/move mounts included).
pub fn stat_dev_user(fs_id: u64) -> u64 {
    stat_dev_for_fs(fs_id).to_user_dev()
}

#[repr(C)]
pub struct Inode {
    // ==================== Core Fields ====================

    /// Filesystem identifier (used as part of icache key to avoid cross-FS collisions)
    pub fs_id: u64,
    /// Inode number (unique within filesystem)
    pub ino: Ino,
    /// Inode mode (file type and permissions)
    pub mode: InodeMode,
    /// File size in bytes
    pub size: AtomicU64,
    /// Device number (for device inodes)
    pub rdev: u64,
    /// Device number (atomic mirror — settable through an Arc<Inode> for
    /// retyped device nodes created by mknod on non-devfs filesystems)
    pub rdev_atomic: AtomicU64,
    /// Owner user ID
    pub uid: AtomicU32,
    /// Owner group ID
    pub gid: AtomicU32,
    /// (negative-lookup memo, 21st successor) Directory content
    /// generation: bumped on every successful mutation dispatched with
    /// this inode as the parent directory (create/mkdir/unlink/rmdir/
    /// rename/link/symlink/mknod). Stamp lives on the INODE, not the
    /// dentry, because bind-mount aliases of one directory are separate
    /// dentries sharing this inode — a memo cached under the sandbox
    /// view must invalidate when the file appears through the host view
    /// (and vice versa). The path walk's memo-hit check compares a
    /// memo child's stamp against this counter.
    pub dir_mut_gen: AtomicU64,
    /// Inode state
    pub state: Spinlock<InodeState>,

    // ==================== Operations ====================

    /// Inode operations (filesystem-specific)
    pub ops: Option<&'static INodeOps>,

    // ==================== Filesystem Linkage ====================

    /// Pointer to superblock (filesystem this inode belongs to)
    /// This is a raw pointer to avoid circular references
    pub sb: Option<*mut u8>,  // Points to filesystem-private data (e.g., Ext4Inode)

    // ==================== Private Data ====================

    /// Private data for filesystem-specific use
    /// For RootFS: points to RootFSNode
    /// For ext4: points to Ext4Inode
    pub private_data: Option<*mut u8>,

    // ==================== Data ====================

    /// File data (used for memory-backed files like RootFS)
    /// For block-backed filesystems, this is None and data is read from disk
    pub data: Spinlock<Option<FileBuffer>>,

    /// Extended attributes: name → value, allocated on the first one.
    /// ext4 fills the map from the disk when it makes the inode
    /// (fs/ext4/xattr.rs); a value a task sets is in the memory of the
    /// inode only, and an icache eviction of the inode loses it (the
    /// write side of the places on the disk is future work).
    pub xattrs: Spinlock<Option<alloc::collections::BTreeMap<alloc::vec::Vec<u8>, alloc::vec::Vec<u8>>>>,

    /// The inode cache's chain link (the reference's i_hash): the next
    /// cached inode of the same hash bucket. Guarded by the inode
    /// cache's lock alone (InodeHashLink).
    pub(crate) i_hash: InodeHashLink,

    /// The access list of the inode (its attribute
    /// `system.posix_acl_access`, parsed) when it has one. fs/xattr.rs
    /// keeps it in step with the attribute. `has_acl` is read on every
    /// permission check and tells whether to look at the list.
    pub acl_access: Spinlock<Option<alloc::sync::Arc<[crate::fs::posix_acl::Entry]>>>,
    pub has_acl: core::sync::atomic::AtomicBool,

    /// chattr-style file flags (FS_*_FL — FS_IMMUTABLE_FL 0x10,
    /// FS_APPEND_FL 0x20, ...), as served by FS_IOC_GETFLAGS/SETFLAGS.
    /// ext4 seeds this from the on-disk i_flags at iget and SETFLAGS
    /// persists it back; all other filesystems keep it in-memory only
    /// (same lifetime caveat as `xattrs`).
    pub ioc_flags: AtomicU32,

    // ==================== Open-description counts ====================
    // (stat-2x lane) The i_readcount/i_writecount analogue, per inode.
    // These replaced a GLOBAL Spinlock<BTreeMap<(u64,u64), OpenCounts>>
    // that every open() and close() locked and walked (register: lock +
    // tree entry; unregister: lock + get_mut + maybe remove) — the
    // readers (execve's ETXTBSY gate, the F_SETLEASE grant checks,
    // break_lease's pending-breaker counts) all arrive with the inode
    // in hand, so per-inode atomics answer them directly. Reference
    // parity: Linux keeps i_readcount/i_writecount as per-inode atomic_t
    // for exactly this reason.
    /// Live open file descriptions on this inode (total).
    pub open_total: AtomicU32,
    /// Of those, the ones opened for write access (O_WRONLY/O_RDWR).
    pub open_write: AtomicU32,
    /// Openers currently BLOCKED in break_lease (pending total).
    pub open_breaking: AtomicU32,
    /// Of those, blocked WRITE-mode breakers (see locks::break_lease).
    pub open_breaking_write: AtomicU32,

    // ==================== Direct I/O ====================

    /// The direct requests in flight on the inode (the low bits, the
    /// reference's i_dio_count) and the gate a change that removes the
    /// inode's blocks holds while it waits for them and makes its change
    /// (the top bit). `fs::dio` is the protocol.
    pub dio_state: AtomicU32,

    // ==================== Reference Counting ====================

    /// Reference count
    ref_count: AtomicU64,
}

impl Drop for Inode {
    fn drop(&mut self) {
        // R20-FS4: reclaim filesystem-private data when the last Arc<Inode>
        // goes away. Every filesystem stashed ownership in raw form
        // (ext4: Box<Ext4Inode> in `sb`; rootfs/devfs: Arc<Node> in
        // `private_data`) and provided a destroy_inode hook for exactly
        // this moment — but nothing ever called it, so every finally
        // dropped inode leaked its Box/Arc reference. The hooks use
        // Option::take(), so they are idempotent.
        if let Some(ops) = self.ops {
            if let Some(destroy_fn) = ops.destroy_inode {
                destroy_fn(self);
            }
        }
        // A cached inode has a chain link holding it, so this runs for
        // one only when that link goes too (a flush, or the head of its
        // chain dropped). Take the rest of the chain off first, one link
        // at a time: letting the fields drop would recurse down the
        // chain, one frame per inode.
        let mut next = self.i_hash.take();
        while let Some(inode) = next {
            next = inode.i_hash.take();
            drop(inode);
        }
    }
}

impl Inode {

    /// The last link of the inode went away: it is being deleted, and
    /// its filesystem frees the on-disk state once the last reference
    /// lets go (`is_dying` is what the destructor reads).
    pub fn mark_dying(&self) {
        *self.state.lock() = InodeState::IDying;
    }

    /// Whether the last link of the inode went away (`mark_dying`).
    pub fn is_dying(&self) -> bool {
        *self.state.lock() == InodeState::IDying
    }

    /// (negative-lookup memo) Invalidate this directory's negative memos
    /// — call on every successful mutation dispatched through this
    /// inode as the parent. One fetch_add; the walk's memo-hit path
    /// compares generations lazily. Shared across bind-mount aliases
    /// (they are separate dentries over this one inode).
    #[inline]
    pub fn dir_mut_gen_bump(&self) {
        self.dir_mut_gen.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    }

    /// (negative-lookup memo) The directory's current content generation.
    #[inline]
    pub fn dir_mut_gen_load(&self) -> u64 {
        self.dir_mut_gen.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Update the CACHED mode word after a successful setattr(ATTR_MODE).
    ///
    /// The icache shares Inode through Arc while the VFS reads `mode`
    /// lock-free (is_fifo/is_directory/bits). Filesystem setattr paths
    /// persist the new mode to their backing store but historically left
    /// this cached copy stale — stat (getattr) and open (cached field)
    /// then DISAGREED: an mknod-retyped FIFO stayed "regular" for every
    /// open while stat reported S_IFIFO, and chmod changes were invisible
    /// to DAC checks. A single aligned u32 volatile store cannot tear on
    /// this target; fences order it against the persisted store.
    pub fn update_cached_mode(&self, mode: InodeMode) {
        let ptr = &self.mode as *const InodeMode as *mut InodeMode;
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        // SAFETY: self is a live shared Inode; the store is aligned and
        // u32-sized (see comment) — concurrent readers observe either the
        // old or the new full word.
        crate::fs::edges::volatile_write(ptr, mode);
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
    }

    /// Create new inode
    pub fn new(ino: Ino, mode: InodeMode) -> Self {
        Self {
            fs_id: 0,
            ino,
            mode,
            size: AtomicU64::new(0),
            rdev: 0,
            rdev_atomic: AtomicU64::new(0),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
            dir_mut_gen: AtomicU64::new(0),
            state: Spinlock::new(InodeState::INew),
            ops: None,
            sb: None,
            private_data: None,
            data: Spinlock::new(None),
            xattrs: Spinlock::new(None),
            i_hash: InodeHashLink::new(),
            acl_access: Spinlock::new(None),
            has_acl: core::sync::atomic::AtomicBool::new(false),
            ioc_flags: AtomicU32::new(0),
            open_total: AtomicU32::new(0),
            open_write: AtomicU32::new(0),
            open_breaking: AtomicU32::new(0),
            open_breaking_write: AtomicU32::new(0),
            dio_state: AtomicU32::new(0),
            ref_count: AtomicU64::new(1),
        }
    }

    /// Create new inode with superblock
    /// Create new inode with superblock
    pub fn with_superblock(ino: Ino, mode: InodeMode, sb: *mut u8) -> Self {
        Self {
            fs_id: 0,
            ino,
            mode,
            size: AtomicU64::new(0),
            rdev: 0,
            rdev_atomic: AtomicU64::new(0),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
            dir_mut_gen: AtomicU64::new(0),
            state: Spinlock::new(InodeState::INew),
            ops: None,
            sb: Some(sb),
            private_data: None,
            data: Spinlock::new(None),
            xattrs: Spinlock::new(None),
            i_hash: InodeHashLink::new(),
            acl_access: Spinlock::new(None),
            has_acl: core::sync::atomic::AtomicBool::new(false),
            ioc_flags: AtomicU32::new(0),
            open_total: AtomicU32::new(0),
            open_write: AtomicU32::new(0),
            open_breaking: AtomicU32::new(0),
            open_breaking_write: AtomicU32::new(0),
            dio_state: AtomicU32::new(0),
            ref_count: AtomicU64::new(1),
        }
    }

    /// Read file data
    pub fn read_data(&self, offset: usize, buf: &mut [u8]) -> usize {
        if let Some(ref data) = *self.data.lock() {
            data.read(offset, buf)
        } else {
            0
        }
    }

    /// Append data at the current end of the file, atomically with
    /// respect to other appenders.
    ///
    /// Linux takes the O_APPEND position under the inode lock
    /// (generic_write_checks), so two writers on DIFFERENT open file
    /// descriptions cannot pick the same offset. The generic path read
    /// the size and then wrote without holding one lock across both, so
    /// two appenders could land on the same offset and the second write
    /// would overwrite the first.
    ///
    /// Returns the offset the data was written at and the byte count.
    pub fn append_data(&self, buf: &[u8]) -> (u64, usize) {
        let mut data_guard = self.data.lock();
        if data_guard.is_none() {
            *data_guard = Some(FileBuffer::new());
        }
        let Some(ref mut data) = *data_guard else {
            return (0, 0);
        };
        let end = data.len();
        let written = data.write(end, buf);
        // Update file size
        let new_size = data.len() as u64;
        self.size.store(new_size, Ordering::Release);
        (end as u64, written)
    }

    /// Write file data
    pub fn write_data(&self, offset: usize, buf: &[u8]) -> usize {
        let mut data_guard = self.data.lock();
        if data_guard.is_none() {
            *data_guard = Some(FileBuffer::new());
        }
        if let Some(ref mut data) = *data_guard {
            let written = data.write(offset, buf);
            // Update file size
            let new_size = data.len() as u64;
            self.size.store(new_size, Ordering::Release);
            written
        } else {
            0
        }
    }

    /// Load file content from bytes
    pub fn load_from_bytes(&self, bytes: &[u8]) {
        let mut data_guard = self.data.lock();
        *data_guard = Some(FileBuffer::from_bytes(bytes));
        self.size.store(bytes.len() as u64, Ordering::Release);
    }

    /// Set inode operations
    pub fn set_ops(&mut self, ops: &'static INodeOps) {
        self.ops = Some(ops);
    }

    /// Set private data
    pub fn set_private_data(&mut self, data: *mut u8) {
        self.private_data = Some(data);
    }

    /// Get file size
    pub fn get_size(&self) -> u64 {
        self.size.load(Ordering::Acquire)
    }

    /// Set file size
    pub fn set_size(&self, size: u64) {
        self.size.store(size, Ordering::Release);
    }

    /// Set the device number through a shared inode (mknod retype path).
    pub fn set_rdev(&self, rdev: u64) {
        self.rdev_atomic.store(rdev, Ordering::Release);
    }

    /// Current device number (atomic mirror wins once set).
    pub fn get_rdev(&self) -> u64 {
        let a = self.rdev_atomic.load(Ordering::Acquire);
        if a != 0 { a } else { self.rdev }
    }

    /// Increment reference count
    pub fn inc_ref(&self) {
        self.ref_count.fetch_add(1, Ordering::AcqRel);
    }

    /// Decrement reference count
    pub fn dec_ref(&self) -> u64 {
        self.ref_count.fetch_sub(1, Ordering::AcqRel) - 1
    }

    /// Get reference count
    pub fn get_ref(&self) -> u64 {
        self.ref_count.load(Ordering::Acquire)
    }

    // ==================== Inode Operations Helpers ====================

    /// Lookup entry in this directory
    ///
    /// # Arguments
    /// - `name`: Entry name to lookup
    ///
    /// # Returns
    /// - `Ok(ino)`: Inode number of found entry
    /// - `Err(errno)`: Error code
    #[inline]
    pub fn op_lookup(&self, name: &[u8]) -> Result<Ino, Errno> {
        if let Some(ops) = self.ops {
            if let Some(lookup_fn) = ops.lookup {
                return lookup_fn(self, name);
            }
        }
        Err(crate::errno::Errno::FunctionNotImplemented)
    }

    /// Create regular file in this directory
    #[inline]
    pub fn op_create(&self, name: &[u8], mode: InodeMode) -> Result<Arc<Inode>, Errno> {
        if let Some(ops) = self.ops {
            if let Some(create_fn) = ops.create {
                return create_fn(self, name, mode);
            }
        }
        Err(crate::errno::Errno::FunctionNotImplemented)
    }

    /// Create directory in this directory
    #[inline]
    pub fn op_mkdir(&self, name: &[u8], mode: InodeMode) -> Result<Arc<Inode>, Errno> {
        if let Some(ops) = self.ops {
            if let Some(mkdir_fn) = ops.mkdir {
                return mkdir_fn(self, name, mode);
            }
        }
        Err(crate::errno::Errno::FunctionNotImplemented)
    }

    /// Remove directory entry (unlink file)
    #[inline]
    pub fn op_unlink(&self, name: &[u8]) -> i32 {
        if let Some(ops) = self.ops {
            if let Some(unlink_fn) = ops.unlink {
                return unlink_fn(self, name);
            }
        }
        crate::errno::Errno::FunctionNotImplemented.as_neg_i32()
    }

    /// Remove empty directory
    #[inline]
    pub fn op_rmdir(&self, name: &[u8]) -> i32 {
        if let Some(ops) = self.ops {
            if let Some(rmdir_fn) = ops.rmdir {
                return rmdir_fn(self, name);
            }
        }
        crate::errno::Errno::FunctionNotImplemented.as_neg_i32()
    }

    /// Create hard link
    #[inline]
    pub fn op_link(&self, name: &[u8], target: &Inode) -> i32 {
        if let Some(ops) = self.ops {
            if let Some(link_fn) = ops.link {
                return link_fn(self, name, target);
            }
        }
        crate::errno::Errno::FunctionNotImplemented.as_neg_i32()
    }

    /// Create symbolic link
    #[inline]
    pub fn op_symlink(&self, name: &[u8], target: &[u8]) -> Result<Arc<Inode>, Errno> {
        if let Some(ops) = self.ops {
            if let Some(symlink_fn) = ops.symlink {
                return symlink_fn(self, name, target);
            }
        }
        Err(crate::errno::Errno::FunctionNotImplemented)
    }

    /// Rename file/directory
    #[inline]
    pub fn op_rename(&self, old_name: &[u8], new_dir: &Inode, new_name: &[u8]) -> i32 {
        if let Some(ops) = self.ops {
            if let Some(rename_fn) = ops.rename {
                return rename_fn(self, old_name, new_dir, new_name);
            }
        }
        crate::errno::Errno::FunctionNotImplemented.as_neg_i32()
    }

    /// Read symbolic link target
    #[inline]
    pub fn op_readlink(&self, buf: &mut [u8]) -> isize {
        if let Some(ops) = self.ops {
            if let Some(readlink_fn) = ops.readlink {
                return readlink_fn(self, buf);
            }
        }
        crate::errno::Errno::FunctionNotImplemented.as_neg_i32() as isize
    }

    /// Get attributes (stat)
    #[inline]
    pub fn op_getattr(&self, stat: &mut crate::fs::Stat) -> i32 {
        if let Some(ops) = self.ops {
            if let Some(getattr_fn) = ops.getattr {
                return getattr_fn(self, stat);
            }
        }
        // Default implementation
        stat.st_ino = self.ino;
        stat.st_mode = self.mode.bits();
        stat.st_size = self.size.load(Ordering::Acquire) as i64;
        0
    }

    /// Set attributes (chmod/chown/truncate)
    #[inline]
    pub fn op_setattr(&self, attr: u32, arg1: u64, arg2: u64) -> i32 {
        let rc = match self.ops.and_then(|ops| ops.setattr) {
            Some(setattr_fn) => setattr_fn(self, attr, arg1, arg2),
            None => crate::errno::Errno::ReadOnlyFileSystem.as_neg_i32(),
        };
        // The access list of the inode follows a new mode
        // (`posix_acl_chmod` at the end of `ext4_setattr`).
        if rc == 0 && attr & setattr_attr::ATTR_MODE != 0 {
            crate::fs::xattr::acl_chmod(self, arg1 as u32);
        }
        rc
    }

    /// Check permission
    #[inline]
    pub fn op_permission(&self, mask: u32) -> i32 {
        if let Some(ops) = self.ops {
            if let Some(perm_fn) = ops.permission {
                return perm_fn(self, mask);
            }
        }
        // Default: allow all
        0
    }
}

/// Create character device inode
pub fn make_char_inode(ino: Ino, rdev: u64) -> Inode {
    let mut inode = Inode::new(ino, InodeMode::new(InodeMode::S_IFCHR | 0o666));
    inode.rdev = rdev;
    inode
}

/// Create regular file inode
pub fn make_reg_inode(ino: Ino, size: u64) -> Inode {
    let inode = Inode::new(ino, InodeMode::new(InodeMode::S_IFREG | 0o666));
    inode.set_size(size);
    inode
}

/// Create regular file inode with data
pub fn make_reg_inode_with_data(ino: Ino, data: &[u8]) -> Inode {
    let inode = Inode::new(ino, InodeMode::new(InodeMode::S_IFREG | 0o666));
    inode.load_from_bytes(data);
    inode
}

/// Create directory inode
pub fn make_dir_inode(ino: Ino) -> Inode {
    Inode::new(ino, InodeMode::new(InodeMode::S_IFDIR | 0o755))
}

/// Create FIFO inode
pub fn make_fifo_inode(ino: Ino) -> Inode {
    Inode::new(ino, InodeMode::new(InodeMode::S_IFIFO | 0o666))
}

// ============================================================================
// Inode cache (icache)
// ============================================================================

/// Inode cache: the number of hash buckets. The table has no cap on its
/// entries (was 256, then 1024 with an eviction on insertion): an entry
/// stays while something holds the inode or it has dirty pages, and it
/// leaves when its last holder lets go (`icache_release`), as in the
/// reference, where an in-memory inode dies with its last reference.
/// Defined locally: config.rs is concurrently edited by other repair
/// agents.
const ICACHE_SIZE: usize = 65536;

/// Inode cache statistics
#[derive(Debug)]
pub struct InodeCacheStats {
    /// Cache hit count
    pub hits: AtomicU64,
    /// Cache miss count
    pub misses: AtomicU64,
    /// Eviction count
    pub evictions: AtomicU64,
}

impl InodeCacheStats {
    pub fn new() -> Self {
        Self {
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    pub fn record_hit(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_eviction(&self) {
        self.evictions.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get_hit_rate(&self) -> f64 {
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = hits + misses;
        if total == 0 {
            0.0
        } else {
            (hits as f64) / (total as f64)
        }
    }
}

/// One link of the inode cache's hash chains (the reference's i_hash:
/// an hlist node inside every struct inode; a bucket is a bare
/// hlist_head). The link holds the reference that keeps the next cached
/// inode alive and, as its mirror, the pointer a chain walk follows.
///
/// INV-ICACHE-LINK: both halves are set and cleared together, under the
/// inode cache's lock: `ptr` is `Arc::as_ptr` of the reference while
/// there is one and null otherwise. An inode is in the cache exactly
/// while a link holds a reference to it (a bucket head or its
/// predecessor's link). Nothing in the cache allocates: putting an
/// inode in is two pointer stores.
pub(crate) struct InodeHashLink {
    inode: Spinlock<Option<Arc<Inode>>>,
    ptr: AtomicPtr<Inode>,
}

impl InodeHashLink {
    const fn new() -> Self {
        Self {
            inode: Spinlock::new(None),
            ptr: AtomicPtr::new(core::ptr::null_mut()),
        }
    }

    /// Point the link at `inode`. The link must be empty (cache lock
    /// held).
    fn set(&self, inode: Arc<Inode>) {
        let ptr = Arc::as_ptr(&inode) as *mut Inode;
        *self.inode.lock() = Some(inode);
        self.ptr.store(ptr, Ordering::Relaxed);
    }

    /// Empty the link and hand back its inode (cache lock held).
    fn take(&self) -> Option<Arc<Inode>> {
        let taken = self.inode.lock().take();
        self.ptr.store(core::ptr::null_mut(), Ordering::Relaxed);
        taken
    }

    /// A new reference to the link's inode (cache lock held).
    fn inode(&self) -> Option<Arc<Inode>> {
        self.inode.lock().clone()
    }
}

/// The link of the chain that starts at `head` and holds the inode
/// `(ino, fs_id)`. Cache lock held.
fn chain_find(head: &InodeHashLink, ino: Ino, fs_id: u64) -> Option<&InodeHashLink> {
    let mut link = head;
    loop {
        let p = link.ptr.load(Ordering::Relaxed);
        if p.is_null() {
            return None;
        }
        // SAFETY: INV-FS-RAWVIEW-3. The pointer is the mirror of the
        // reference this link holds (INV-ICACHE-LINK), both written only
        // under the cache lock this caller holds: the inode is alive for
        // the borrow and nothing writes its number or filesystem id.
        let node: &Inode = crate::fs::edges::raw_ref(p);
        if node.ino == ino && node.fs_id == fs_id {
            return Some(link);
        }
        link = &node.i_hash;
    }
}

/// Finish an unlink begun with `link.take()`: `taken` is the inode that
/// link held, and `link` stands empty (cache lock held). The inode's
/// successor in the chain moves up to the link.
fn unlink_taken(link: &InodeHashLink, taken: Arc<Inode>) -> Arc<Inode> {
    if let Some(successor) = taken.i_hash.take() {
        link.set(successor);
    }
    taken
}

/// Take the inode `(ino, fs_id)` out of its chain, if a link holds it
/// (cache lock held).
fn chain_remove(head: &InodeHashLink, ino: Ino, fs_id: u64) -> Option<Arc<Inode>> {
    let link = chain_find(head, ino, fs_id)?;
    Some(unlink_taken(link, link.take()?))
}

/// Hash table bucket: the inodes whose key hashes here.
///
/// INV-ICACHE-IDENTITY: the cache is the identity map of the on-disk
/// inodes. A lookup that finds an entry gets THE VFS inode of that
/// on-disk inode, the one object that every open file, cached dentry
/// and writeback of it share. An entry leaves the cache only when
/// nobody outside it holds the inode and it has no dirty page-cache
/// page (`icache_entry_evictable`). The reference keeps the same rule:
/// an in-memory inode stays in its hash until its last reference goes,
/// and one with dirty pages is never put on the inode LRU at all
/// (`__inode_add_lru` leaves out `I_DIRTY_ALL` and a mapping that is
/// not shrinkable).
///
/// Before 2026-12-08 a bucket held one inode and a new arrival
/// overwrote the bucket whatever the occupant was. Inode numbers
/// collide in the 1024 buckets all through a system start, so the
/// inode of an open file kept being dropped from the map while its
/// dentry still held it. Writeback then built a second VFS inode for
/// the same on-disk inode, allocated the blocks and wrote them, and
/// the next open by path got the first object back from its dentry:
/// its cached block map had no extent, the file read as a hole, and
/// 1000 written bytes came back as 1000 zeros (suite test `writeback
/// after inode cache eviction`). On the OH image the files written at
/// 2 s of uptime on the debug disk read back as zeros 100 s later.
///
/// A bucket is the head link of the chain of the inodes whose key hashes
/// to it. The table has 65,536 buckets: a big walk caches hundreds of
/// thousands of inodes, and a chain walk touches one object per link,
/// so the chains stay short (four at 250,000 inodes; the 1024 buckets
/// this had put 244 on one chain).

/// Inode hash table
pub(super) struct InodeCache {
    /// The head link of every chain (heap-allocated to avoid a large
    /// stack allocation)
    buckets: alloc::boxed::Box<[InodeHashLink]>,
    /// Number of entries in cache
    count: usize,
    /// Statistics
    stats: InodeCacheStats,
}

/// Global Inode cache
static ICACHE: Spinlock<Option<InodeCache>> = Spinlock::new(None);

/// (perf-path lane) Inode-identity generation: bumped on every icache
/// membership change (insert / replace / evict / remove). Dentries stamp
/// the generation they last refreshed at, so a walk can decide with ONE
/// Relaxed load whether its cached inode Arc is still the icache's
/// current object for that (ino, fs_id) — replacing the per-component
/// global-lock icache_lookup on the dcache-hit fast path. The mapping
/// only ever changes when the bucket set changes, which is exactly what
/// bumps this counter.
static ICACHE_REGEN: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(1);

/// (perf-path lane) Current inode-identity generation (see ICACHE_REGEN).
#[inline]
pub fn icache_regen() -> u64 {
    ICACHE_REGEN.load(Ordering::Relaxed)
}

/// (reclaim) Entries of the inode cache: the count the cache keeps
/// under its lock, mirrored in an atomic for readers that must not take
/// that lock (/proc/meminfo, the allocation-failure report).
static ICACHE_LIVE: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// (reclaim) Entries of the inode cache.
pub fn icache_live() -> usize {
    ICACHE_LIVE.load(Ordering::Relaxed)
}

/// Initialize Inode cache
///
/// (perf-syscall lane) The init check used to take the global ICACHE
/// spinlock on EVERY lookup — this runs once per boot, so a lock-free
/// done-flag fronts it. On the walk path icache_lookup is called per
/// component; the saved lock pair was pure overhead after boot.
static ICACHE_INIT_DONE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
fn icache_init() {
    if ICACHE_INIT_DONE.load(Ordering::Acquire) {
        return;
    }
    let mut cache = ICACHE.lock();
    if cache.is_some() {
        ICACHE_INIT_DONE.store(true, Ordering::Release);
        return;  // Already initialized
    }

    // Heap-allocate bucket array to avoid large stack allocation
    let buckets: alloc::vec::Vec<InodeHashLink> =
        (0..ICACHE_SIZE).map(|_| InodeHashLink::new()).collect();

    *cache = Some(InodeCache {
        buckets: buckets.into_boxed_slice(),
        count: 0,
        stats: InodeCacheStats::new(),
    });
    ICACHE_INIT_DONE.store(true, Ordering::Release);
}

/// (perf-syscall lane) Hit/miss counters are diagnostics; the fetch_adds
/// ran on every lookup of every walk component. Armed on demand (the
/// LRU time updates stay unconditional — eviction order is functional).
static ICACHE_STATS_ARMED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
pub fn icache_stats_arm(on: bool) {
    ICACHE_STATS_ARMED.store(on, Ordering::Relaxed);
}

/// Calculate hash value
///
/// Uses FNV-1a hash algorithm with both fs_id and ino
fn inode_hash(ino: Ino, fs_id: u64) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;  // FNV offset basis

    // Mix filesystem identifier
    hash ^= fs_id;
    hash = hash.wrapping_mul(0x100000001b3);

    // Mix inode number
    hash ^= ino;
    hash = hash.wrapping_mul(0x100000001b3);

    hash
}

/// Lookup in Inode cache
///
pub fn icache_lookup(ino: Ino, fs_id: u64) -> Option<Arc<Inode>> {
    // Ensure cache is initialized
    icache_init();

    let cache = ICACHE.lock();
    let cache_inner = cache.as_ref()?;

    // Calculate hash value
    let hash = inode_hash(ino, fs_id);
    let index = (hash as usize) % ICACHE_SIZE;

    let Some(inode) = chain_find(&cache_inner.buckets[index], ino, fs_id).and_then(|link| link.inode()) else {
        // Record miss (diagnostics only — armed on demand)
        if ICACHE_STATS_ARMED.load(Ordering::Relaxed) {
            cache_inner.stats.record_miss();
        }
        return None;
    };

    // Record hit (diagnostics only — armed on demand)
    if ICACHE_STATS_ARMED.load(Ordering::Relaxed) {
        cache_inner.stats.record_hit();
    }
    Some(inode)
}

/// Whether the inode has dirty page-cache pages. A buffered write keeps
/// the bytes in those pages and the new file size in this object; the
/// on-disk inode gets both when writeback runs, and writeback runs
/// through this object (the writeback resolver finds it here).
///
/// Lock order: ICACHE, then the page cache's per-inode lock, read only.
/// The page cache never takes ICACHE.
fn icache_entry_has_dirty_pages(inode: &Inode) -> bool {
    // Only an ext4 inode carries its filesystem in fs_id (the instance
    // pointer); the page cache keys its entries by that pair.
    inode.fs_id != 0
        && crate::fs::page_cache::get_page_cache()
            .dirty_extent_hint(inode.fs_id, inode.ino)
            .is_some()
}

/// Whether the cache may drop the entry (INV-ICACHE-IDENTITY): nobody
/// outside the cache holds the inode, and it has no dirty page.
fn icache_entry_evictable(inode: &Arc<Inode>) -> bool {
    // The cache (the chain link) holds one of possibly several Arc
    // references; an inode with another holder is an open file's or a
    // dentry's.
    Arc::strong_count(inode) == 1 && !icache_entry_has_dirty_pages(inode)
}

/// Add Inode to cache. The entry stays until its release
/// (`icache_release`) or an explicit `icache_remove`: nothing is
/// evicted to make room (the reference's inode hash has no cap either).
/// Until 2026-12-12 an arrival past a cap replaced or searched for an
/// evictable entry under the cache lock with interrupts off; with every
/// inode held by a dentry the search found nothing and its cost grew
/// with the table (the stock OH boot: 150,000 held entries).
pub fn icache_add(inode: Arc<Inode>) {
    drop(icache_get_or_insert(inode));
}

/// Add an inode to the cache, or take the one already under its key:
/// what comes back is the inode the cache holds from now on, the
/// caller's own when it arrived first and the other one when it did
/// not.
///
/// The reference's `inode_insert5` fails an insert that finds its key
/// taken (EEXIST), and `iget5_locked` then keeps the inode that won and
/// drops the one it built (`iget_failed`). A caller that went on with
/// its own inode after a plain add found the key taken held a second
/// in-memory inode of one on-disk inode that no lookup could reach: two
/// lookups that missed the same directory entry together left the one
/// that arrived second with an inode outside the cache (2026-12-24).
pub fn icache_get_or_insert(inode: Arc<Inode>) -> Arc<Inode> {
    // Ensure cache is initialized
    icache_init();

    // Get inode number and fs_id (outside cache lock)
    let ino = inode.ino;
    let fs_id = inode.fs_id;

    // Calculate hash value
    let hash = inode_hash(ino, fs_id);

    let mut cache = ICACHE.lock();
    let inner = cache.as_mut().expect("icache not initialized");

    let index = (hash as usize) % ICACHE_SIZE;
    let head = &inner.buckets[index];
    match chain_find(head, ino, fs_id).and_then(|link| link.inode()) {
        // Already in cache: that inode is the one
        Some(standing) if !standing.is_dying() => return standing,
        // An inode whose last link went away keeps its number until it
        // leaves the cache: nothing is inserted under it, and the arrival
        // keeps its own (`ext4_iget` reads the disk for such a number).
        Some(_) => return inode,
        None => {}
    }
    // In front of the chain: the new inode's link takes the old chain,
    // the head the new inode. Nothing here allocates (INV-ICACHE-LINK).
    let old = head.take();
    if let Some(old) = old {
        inode.i_hash.set(old);
    }
    head.set(inode.clone());
    inner.count += 1;
    ICACHE_LIVE.fetch_add(1, Ordering::Relaxed);
    // (perf-path lane) membership changed — invalidate the walk-side
    // generation fast path (see ICACHE_REGEN).
    ICACHE_REGEN.fetch_add(1, Ordering::Relaxed);
    inode
}

/// An inode whose last holder outside the cache may have gone: the entry
/// leaves the cache now when nothing else holds the inode and it has no
/// dirty page-cache page (`icache_entry_evictable`). Otherwise it stays,
/// and the next release attempt finds it (a dentry's death, a closed
/// file, a completed writeback all call this).
///
/// This is the reference's `iput` reaching a zero count: the in-memory
/// inode is evicted at once. Called from the places where a holder lets
/// go; the caller needs no proof that it held the last reference.
///
/// The generation is not bumped: an evictable entry has no other
/// holder, so no dentry can be caching this object.
pub fn icache_release(ino: Ino, fs_id: u64) {
    if !ICACHE_INIT_DONE.load(Ordering::Acquire) {
        return;
    }
    let taken = {
        let mut cache = ICACHE.lock();
        let Some(inner) = cache.as_mut() else {
            return;
        };
        let hash = inode_hash(ino, fs_id);
        let index = (hash as usize) % ICACHE_SIZE;
        let head = &inner.buckets[index];
        let Some(link) = chain_find(head, ino, fs_id) else {
            return;
        };
        // The link's reference in hand while the link stands empty: the
        // count then says whether anything else holds the inode. (A
        // second reference taken for the test would answer "yes".)
        let Some(inode) = link.take() else {
            return;
        };
        if !icache_entry_evictable(&inode) {
            link.set(inode);
            return;
        }
        let old = unlink_taken(link, inode);
        inner.count -= 1;
        ICACHE_LIVE.fetch_sub(1, Ordering::Relaxed);
        inner.stats.record_eviction();
        Some(old)
    };
    // The last reference may run the inode's destructor (it frees the
    // filesystem's private data): not under the cache lock.
    drop(taken);
}

/// Remove from Inode cache
///
pub fn icache_remove(ino: Ino, fs_id: u64) {
    // Ensure cache is initialized
    icache_init();

    let mut cache = ICACHE.lock();
    let Some(inner) = cache.as_mut() else {
        return;
    };

    // Calculate hash value
    let hash = inode_hash(ino, fs_id);
    let index = (hash as usize) % ICACHE_SIZE;

    // Remove the inode's link from its chain
    let removed = chain_remove(&inner.buckets[index], ino, fs_id);
    if removed.is_some() {
        inner.count -= 1;
        ICACHE_LIVE.fetch_sub(1, Ordering::Relaxed);
        // (perf-path lane) membership changed — see ICACHE_REGEN.
        ICACHE_REGEN.fetch_add(1, Ordering::Relaxed);
    }
    drop(cache);
    // Not under the cache lock (see icache_add).
    drop(removed);
}

/// Number of buckets of the inode cache (the table holds at most that
/// many entries plus the ones no arrival may drop).
pub fn icache_capacity() -> usize {
    ICACHE_SIZE
}

/// Get cache statistics
pub fn icache_stats() -> (usize, usize) {
    // Ensure cache is initialized
    icache_init();

    let cache = ICACHE.lock();
    let cache_inner = cache.as_ref().expect("icache not initialized");

    (cache_inner.count, ICACHE_SIZE)
}

/// Get detailed cache statistics
pub fn icache_stats_detailed() -> (u64, u64, u64, f64) {
    // Ensure cache is initialized
    icache_init();

    let cache = ICACHE.lock();
    let cache_inner = cache.as_ref().expect("icache not initialized");

    (
        cache_inner.stats.hits.load(Ordering::Relaxed),
        cache_inner.stats.misses.load(Ordering::Relaxed),
        cache_inner.stats.evictions.load(Ordering::Relaxed),
        cache_inner.stats.get_hit_rate(),
    )
}

/// Clear Inode cache
///
pub fn icache_flush() {
    // Ensure cache is initialized
    icache_init();

    // Taken before the lock: nothing allocates under it.
    let mut heads: alloc::vec::Vec<Option<Arc<Inode>>> =
        alloc::vec::Vec::with_capacity(ICACHE_SIZE);
    {
        let mut cache = ICACHE.lock();
        let inner = cache.as_mut().expect("icache not initialized");

        // Every chain's head; the inodes go after the lock (their
        // destructors free filesystem data).
        for head in inner.buckets.iter() {
            heads.push(head.take());
        }

        inner.count = 0;
        ICACHE_LIVE.store(0, Ordering::Relaxed);
        // (perf-path lane) full flush — every identity mapping changed.
        ICACHE_REGEN.fetch_add(1, Ordering::Relaxed);
    }
    drop(heads);
}
