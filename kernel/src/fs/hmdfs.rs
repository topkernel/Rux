#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! hmdfs: the distributed filesystem's view of the local device.
//!
//! The reference `fs/hmdfs` publishes one local directory per mount and
//! merges into it the directories the other devices of the account share
//! over the network. With no peer and no cloud device connected, which is
//! the whole of it on a single machine, its namespace is:
//!
//! ```text
//! <mount point>            drwxr-x--- 1008 1008
//! ├── device_view/         drwxr-x--- 1008 1008
//! │   ├── local            the lower directory
//! │   └── cloud/           drwxrwx--- 1008 1008   (no cloud device: empty)
//! ├── merge_view           the lower directory            (option "merge")
//! └── cloud_merge_view     the lower directory            (option "merge")
//! ```
//!
//! A merge view is the union of `device_view/<device>/<name>` over the
//! connected devices, so with one local device it is identical to `local`
//! (`hmdfs_lookup_merge`, `hmdfs_lookup_cloud_merge`). With the option
//! `cloud_disk` the root itself is the local view (`fill_root_inode`) and
//! the mount exposes the lower directory.
//!
//! The view directories (`device_view`, `cloud`) are this module's own
//! inodes. The entries that name the lower directory (`local`,
//! `merge_view`, `cloud_merge_view`) resolve to the lower directory's
//! inode itself, the way a bind mount of it does: every operation below
//! them is the lower filesystem's, so a write through a view is a write
//! to the lower filesystem. The reference presents `local` through an
//! inode of its own (mode 0770, owner 1008) stacked over the lower one;
//! here stat(2) on that entry reports the lower directory's own mode and
//! owner.
//!
//! Mount options (`hmdfs_parse_options`): `local_dst=` (required),
//! `cache_dir=`, `cloud_dir=`, `ra_pages=`, `user_id=`, `merge`,
//! `cloud_disk`, `sensitive`, `no_offline_stash`, `no_dentry_cache`. A
//! missing option string, an unknown option and a malformed number are
//! EINVAL. The mount source is the lower directory: it must exist and be
//! a directory (`kern_path(dev_name, LOOKUP_FOLLOW | LOOKUP_DIRECTORY)`).
//!
//! statfs(2) on the view directories reports the lower filesystem's
//! numbers with this filesystem's type (`hmdfs_statfs`).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use crate::errno::{self, Errno};
use crate::fs::inode::{file_type, setattr_attr, Ino, Inode, InodeMode, INodeOps, VfsDirEntry};
use crate::fs::Stat;
use crate::sync::spinlock::Spinlock;

/// statfs(2) f_type (the reference HMDFS_SUPER_MAGIC).
pub const HMDFS_SUPER_MAGIC: u64 = 0x2020_0302;

/// icache identity: one fs_id per mount instance (the tmpfs scheme).
const FS_ID_HMDFS_BASE: u64 = 0x484d_4453_0000_0000;
static INSTANCE: AtomicU64 = AtomicU64::new(1);

/// Owner of the view directories (the reference's
/// hmdfs_root_inode_perm_init: OID_USER_DATA_RW).
const OWNER: u32 = 1008;

/// The reference rejects an option string of a page or longer.
const PAGE_SIZE: usize = 4096;

const INO_ROOT: u64 = 1;
const INO_DEVICE_VIEW: u64 = 2;
const INO_CLOUD: u64 = 3;

/// Which view directory an inode stands for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The mount point.
    Root,
    /// `device_view`.
    DeviceView,
    /// `device_view/cloud`, the cloud device's directory.
    Cloud,
}

/// Per-inode data (Inode::private_data, reclaimed by hmdfs_destroy_inode).
struct HmdfsEntry {
    kind: Kind,
    sb: Arc<HmdfsSuper>,
    /// atime, mtime, ctime in seconds; setattr keeps them current.
    times: [AtomicI64; 3],
}

/// One mount instance.
struct HmdfsSuper {
    fs_id: u64,
    /// Option `merge`: the root lists the two merge views.
    merge: bool,
    /// The lower directory (the mount source).
    lower: Arc<Inode>,
    /// The instance's view directories: one Inode object per node.
    nodes: Spinlock<BTreeMap<u64, Arc<Inode>>>,
}

/// The options the namespace layout depends on.
struct Options {
    local_dst: bool,
    merge: bool,
    cloud_disk: bool,
}

fn parse_u64(value: &str) -> Result<u64, i32> {
    value.parse::<u64>().map_err(|e| match e.kind() {
        core::num::IntErrorKind::PosOverflow => errno::Errno::ValueTooLarge.as_neg_i32(),
        _ => errno::Errno::InvalidArgument.as_neg_i32(),
    })
}

/// `hmdfs_parse_options`: option string -> Options.
fn parse_options(data: &str) -> Result<Options, i32> {
    let einval = errno::Errno::InvalidArgument.as_neg_i32();
    if data.len() >= PAGE_SIZE {
        return Err(einval);
    }
    let mut opts = Options { local_dst: false, merge: false, cloud_disk: false };
    for tok in data.split(',') {
        match tok {
            "" => {}
            "merge" => opts.merge = true,
            "cloud_disk" => opts.cloud_disk = true,
            "sensitive" | "no_offline_stash" | "no_dentry_cache" => {}
            _ => {
                let (key, value) = tok.split_once('=').ok_or(einval)?;
                match key {
                    "local_dst" => opts.local_dst = true,
                    "cache_dir" | "cloud_dir" => {}
                    "ra_pages" => {
                        parse_u64(value)?;
                    }
                    "user_id" => {
                        if parse_u64(value)? > u32::MAX as u64 {
                            return Err(errno::Errno::ValueTooLarge.as_neg_i32());
                        }
                    }
                    _ => return Err(einval),
                }
            }
        }
    }
    if !opts.local_dst {
        return Err(einval);
    }
    Ok(opts)
}

/// Get or create the instance's Inode for a view directory. Two callers
/// racing on the same node adopt one object (the table is the authority).
fn node(sb: &Arc<HmdfsSuper>, ino: u64, kind: Kind) -> Arc<Inode> {
    {
        let table = sb.nodes.lock();
        if let Some(existing) = table.get(&ino) {
            return existing.clone();
        }
    }
    let fresh = Arc::new(build_node(sb, ino, kind));
    let mut table = sb.nodes.lock();
    if let Some(existing) = table.get(&ino) {
        return existing.clone();
    }
    table.insert(ino, fresh.clone());
    fresh
}

fn nlink_of(kind: Kind, merge: bool) -> u32 {
    match kind {
        Kind::Root => 2 + 1 + if merge { 2 } else { 0 },
        Kind::DeviceView => 2 + 2,
        Kind::Cloud => 2,
    }
}

fn build_node(sb: &Arc<HmdfsSuper>, ino: u64, kind: Kind) -> Inode {
    let mode = match kind {
        Kind::Root | Kind::DeviceView => 0o750,
        Kind::Cloud => 0o770,
    };
    // The view inode starts with the lower directory's times.
    let mut lower_stat = Stat::new();
    let times = if sb.lower.op_getattr(&mut lower_stat) == 0 {
        [lower_stat.st_atime, lower_stat.st_mtime, lower_stat.st_ctime]
    } else {
        [0; 3]
    };
    let entry = Box::new(HmdfsEntry {
        kind,
        sb: sb.clone(),
        times: times.map(AtomicI64::new),
    });
    let mut inode = Inode::new(ino, InodeMode::new(InodeMode::S_IFDIR | mode));
    inode.fs_id = sb.fs_id;
    inode.ops = Some(&HMDFS_INODE_OPS);
    inode.uid.store(OWNER, Ordering::Relaxed);
    inode.gid.store(OWNER, Ordering::Relaxed);
    inode.private_data = Some(Box::into_raw(entry) as *mut u8);
    inode
}

/// Build a mount instance and return its root inode for vfs_mount().
pub fn mount_instance(source: &str, data: Option<&str>) -> Result<Arc<Inode>, i32> {
    let data = data.ok_or(errno::Errno::InvalidArgument.as_neg_i32())?;
    let opts = parse_options(data)?;
    // path_lookup follows a final symlink; the directory test is ours
    // (passing lookup_flags::LOOKUP_DIRECTORY would read as
    // LOOKUP_NOFOLLOW to path_lookup).
    let lower = crate::fs::vfs::path_lookup(source, 0)?
        .inode
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    if !lower.mode.is_directory() {
        return Err(errno::Errno::NotADirectory.as_neg_i32());
    }
    if opts.cloud_disk {
        return Ok(lower);
    }
    let sb = Arc::new(HmdfsSuper {
        fs_id: FS_ID_HMDFS_BASE | INSTANCE.fetch_add(1, Ordering::AcqRel),
        merge: opts.merge,
        lower,
        nodes: Spinlock::new(BTreeMap::new()),
    });
    Ok(node(&sb, INO_ROOT, Kind::Root))
}

/// The lower directory behind a view inode (statfs and tests read it).
pub fn lower_of(inode: &Inode) -> Option<Arc<Inode>> {
    entry_of(inode).map(|e| e.sb.lower.clone())
}

// ============================================================================
// Inode operations
// ============================================================================

/// Recover the entry data from an inode.
fn entry_of(inode: &Inode) -> Option<&HmdfsEntry> {
    crate::fs::edges::privdata_ref::<HmdfsEntry>(inode)
}

/// hmdfs lookup: child inode number. The entries naming the lower
/// directory answer with its inode number.
fn hmdfs_lookup(dir: &Inode, name: &[u8]) -> Result<Ino, Errno> {
    let entry = entry_of(dir).ok_or(Errno::NotADirectory)?;
    match (entry.kind, name) {
        (Kind::Root, b"device_view") => Ok(INO_DEVICE_VIEW),
        (Kind::Root, b"merge_view" | b"cloud_merge_view") if entry.sb.merge => {
            Ok(entry.sb.lower.ino)
        }
        (Kind::DeviceView, b"local") => Ok(entry.sb.lower.ino),
        (Kind::DeviceView, b"cloud") => Ok(INO_CLOUD),
        _ => Err(Errno::NoSuchFileOrDirectory),
    }
}

/// hmdfs iget: the child's Inode, by name. The lower directory comes
/// back as its own inode.
fn hmdfs_iget(parent: &Inode, name: &[u8], _ino: Ino) -> Result<Arc<Inode>, Errno> {
    let entry = entry_of(parent).ok_or(Errno::NotADirectory)?;
    let sb = entry.sb.clone();
    match (entry.kind, name) {
        (Kind::Root, b"device_view") => Ok(node(&sb, INO_DEVICE_VIEW, Kind::DeviceView)),
        (Kind::Root, b"merge_view" | b"cloud_merge_view") if sb.merge => Ok(sb.lower.clone()),
        (Kind::DeviceView, b"local") => Ok(sb.lower.clone()),
        (Kind::DeviceView, b"cloud") => Ok(node(&sb, INO_CLOUD, Kind::Cloud)),
        _ => Err(Errno::NoSuchFileOrDirectory),
    }
}

fn dir_entry(name: &[u8], ino: u64) -> VfsDirEntry {
    VfsDirEntry { ino, name: name.to_vec(), file_type: file_type::DT_DIR }
}

/// hmdfs readdir, in the reference's order (hmdfs_root_iterate,
/// hmdfs_device_iterate).
fn hmdfs_readdir(inode: &Inode) -> Option<Vec<VfsDirEntry>> {
    let entry = entry_of(inode)?;
    let lower_ino = entry.sb.lower.ino;
    let mut out = Vec::new();
    match entry.kind {
        Kind::Root => {
            out.push(dir_entry(b"device_view", INO_DEVICE_VIEW));
            if entry.sb.merge {
                out.push(dir_entry(b"merge_view", lower_ino));
                out.push(dir_entry(b"cloud_merge_view", lower_ino));
            }
        }
        Kind::DeviceView => {
            out.push(dir_entry(b"local", lower_ino));
            out.push(dir_entry(b"cloud", INO_CLOUD));
        }
        Kind::Cloud => {}
    }
    Some(out)
}

/// hmdfs getattr.
fn hmdfs_getattr(inode: &Inode, stat: &mut Stat) -> i32 {
    let entry = match entry_of(inode) {
        Some(e) => e,
        None => return errno::Errno::NoSuchFileOrDirectory.as_neg_i32(),
    };
    let t = |i: usize| entry.times[i].load(Ordering::Relaxed);
    stat.st_ino = inode.ino;
    stat.st_mode = inode.mode.bits();
    stat.st_nlink = nlink_of(entry.kind, entry.sb.merge);
    stat.st_uid = inode.uid.load(Ordering::Relaxed);
    stat.st_gid = inode.gid.load(Ordering::Relaxed);
    stat.st_rdev = 0;
    stat.st_size = 4096;
    stat.st_blksize = 4096;
    stat.st_blocks = 8;
    stat.st_atime = t(0);
    stat.st_atime_nsec = 0;
    stat.st_mtime = t(1);
    stat.st_mtime_nsec = 0;
    stat.st_ctime = t(2);
    stat.st_ctime_nsec = 0;
    0
}

/// hmdfs setattr: the generic in-memory kind (the reference view inodes
/// carry no setattr op, so notify_change updates the inode itself).
fn hmdfs_setattr(inode: &Inode, attr: u32, arg1: u64, arg2: u64) -> i32 {
    let entry = match entry_of(inode) {
        Some(e) => e,
        None => return errno::Errno::NoSuchFileOrDirectory.as_neg_i32(),
    };
    match attr {
        setattr_attr::ATTR_MODE => {
            let new_mode = InodeMode::S_IFDIR | (arg1 as u32 & 0o7777);
            inode.update_cached_mode(InodeMode::new(new_mode));
            entry.times[2].store(crate::drivers::rtc::wall_secs() as i64, Ordering::Relaxed);
            0
        }
        setattr_attr::ATTR_UID_GID => {
            // arg1 = uid, arg2 = gid; u32::MAX leaves one unchanged.
            if arg1 != u32::MAX as u64 {
                inode.uid.store(arg1 as u32, Ordering::Relaxed);
            }
            if arg2 != u32::MAX as u64 {
                inode.gid.store(arg2 as u32, Ordering::Relaxed);
            }
            entry.times[2].store(crate::drivers::rtc::wall_secs() as i64, Ordering::Relaxed);
            0
        }
        setattr_attr::ATTR_ATIME => {
            entry.times[0].store(arg1 as i64, Ordering::Relaxed);
            0
        }
        setattr_attr::ATTR_MTIME => {
            entry.times[1].store(arg1 as i64, Ordering::Relaxed);
            0
        }
        // A directory has no size to set.
        setattr_attr::ATTR_SIZE => errno::Errno::IsADirectory.as_neg_i32(),
        _ => errno::Errno::OperationNotSupported.as_neg_i32(),
    }
}

/// hmdfs get_file_ops: a view directory is read with the directory ops.
fn hmdfs_get_file_ops(inode: &Inode) -> Option<&'static crate::fs::file::FileOps> {
    if inode.mode.is_directory() {
        Some(&crate::fs::file::DIR_FILE_OPS)
    } else {
        None
    }
}

/// hmdfs destroy_inode: reclaim the leaked Box<HmdfsEntry>.
fn hmdfs_destroy_inode(inode: &mut Inode) {
    if let Some(ptr) = inode.private_data.take() {
        drop(crate::fs::edges::box_take(ptr as *mut HmdfsEntry));
    }
}

/// hmdfs inode operations table.
pub static HMDFS_INODE_OPS: INodeOps = INodeOps {
    lookup: Some(hmdfs_lookup),
    create: None,
    link: None,
    unlink: None,
    symlink: None,
    mkdir: None,
    rmdir: None,
    mknod: None,
    rename: None,
    readlink: None,
    get_file_ops: Some(hmdfs_get_file_ops),
    readdir: Some(hmdfs_readdir),
    readdir_fill: None,
    readdir_cacheable: false,
    open: None,
    permission: None, // default DAC path
    getattr: Some(hmdfs_getattr),
    setattr: Some(hmdfs_setattr),
    iget: Some(hmdfs_iget),
    destroy_inode: Some(hmdfs_destroy_inode),
};
