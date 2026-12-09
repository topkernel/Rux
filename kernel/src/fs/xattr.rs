//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Extended attributes (P1 xattr minimal implementation)
//!
//! Storage model: the name → value map lives on the VFS `Inode`
//! (`Inode.xattrs`), so all filesystems that share VFS inodes get xattrs
//! for free. ext4 fills the map from the disk when an inode becomes a
//! VFS inode (fs/ext4/xattr.rs). Values a task sets are in-memory only:
//! - ext4 does not persist them — after icache eviction of the inode (or
//!   reboot) the attributes are gone (documented limitation; the write
//!   side of the on-disk attribute places is future work).
//! - rootfs/tmpfs/devfs/procfs inodes are memory-resident, so xattrs on
//!   them survive as long as the inode does.
//!
//! Namespaces (Linux semantics, minimal):
//! - `user.*`        — read/write for everyone subject to file permission
//! - `trusted.*`     — requires CAP_SYS_ADMIN
//! - `security.*`    — requires CAP_SETFCAP for `security.capability`
//!                     (commoncap), CAP_SYS_ADMIN for the rest (a real
//!                     LSM would own these; we only store them)
//! - `system.*`      — the two access lists of POSIX and nothing else
//!                     (fs/posix_acl.rs says who may set them)
//! - anything else without a `<ns>.` shape → EINVAL; unknown namespace →
//!   EOPNOTSUPP (Linux returns EOPNOTSUPP when no handler matches).

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use core::sync::atomic::Ordering::Relaxed;

use crate::errno;
use crate::fs::inode::{setattr_attr, Inode, InodeMode};
use crate::fs::posix_acl::{self, Entry};

/// The parsed access list of an inode.
type List = alloc::sync::Arc<[Entry]>;

/// The credentials of the calling task, or those of the kernel.
fn caller() -> crate::process::task::Cred {
    if let Some(task) = crate::sched::current() {
        task.cred().clone()
    } else {
        crate::process::task::Cred::new_init()
    }
}

/// Whether a name is one of the two access lists.
fn is_acl(name: &[u8]) -> bool {
    name == posix_acl::XATTR_ACCESS || name == posix_acl::XATTR_DEFAULT
}

/// Whether the calling task is the owner of the inode, or holds a
/// capability for it (`inode_owner_or_capable`, `privileged_wrt_inode_uidgid`).
fn owner_or_capable(inode: &Inode, cap: u32) -> bool {
    let cred = caller();
    cred.fsuid == inode.uid.load(Relaxed) || crate::security::has_capability(&cred, cap)
}

/// XATTR_NAME_SELINUX (UAPI): the LSM label attribute.
const XATTR_NAME_SELINUX: &[u8] = b"security.selinux";

/// The label an SELinux-enabled Linux kernel reports for an inode that was
/// never explicitly labeled (the unlabeled fallback type; OH contexts drop
/// the `_t` suffix, matching libhap_restorecon's DEFAULT_CONTEXT).
///
/// R1 (0xd000008 spawn gate): with SELinux "enabled" (selinuxfs mounted) a
/// real kernel OWNS every inode label, so getxattr(security.selinux) never
/// returns ENODATA. Rux stores labels lazily, so a freshly mkdir'ed dir has
/// none — and OH's libselinux `lgetfilecon` maps ENODATA to -1, which makes
/// libhap_restorecon's `GetSecontext` abort, which makes installd's
/// `CreateBundleDataDir` return early AFTER creating base/<bundle> but
/// BEFORE creating database/<bundle> — the exact sandbox bind whose absence
/// fails every app spawn with APPSPAWN_SANDBOX_MOUNT_FAIL (0xd000008).
/// Reporting the unlabeled fallback here is the Linux ABI; callers that
/// compare labels then lsetfilecon their real label over it.
const DEFAULT_SELINUX_CONTEXT: &[u8] = b"u:object_r:unlabeled:s0";

/// XATTR_SIZE_MAX (Linux): 64 KiB per value.
pub const XATTR_SIZE_MAX: usize = 65536;
/// XATTR_NAME_MAX (Linux): 255 bytes.
pub const XATTR_NAME_MAX: usize = 255;
/// XATTR_LIST_MAX (Linux): 64 KiB serialized name list.
pub const XATTR_LIST_MAX: usize = 65536;

/// setxattr flags (UAPI).
pub const XATTR_CREATE: i32 = 1;
pub const XATTR_REPLACE: i32 = 2;

/// Validate an xattr name and check create permission for its namespace.
/// Typed `Errno` on failure (mapped to the ABI at the boundary).
fn check_name(name: &[u8]) -> Result<(), errno::Errno> {
    // Linux xattr name length check returns ERANGE — LTP setxattr01 cases
    // 2 (over XATTR_NAME_MAX) and 7 (zero-length key) both expect ERANGE,
    // not EINVAL.
    if name.is_empty() || name.len() > XATTR_NAME_MAX {
        return Err(errno::Errno::ResultTooLarge);
    }
    let dot = match name.iter().position(|&b| b == b'.') {
        Some(d) => d,
        None => return Err(errno::Errno::InvalidArgument), // no namespace prefix
    };
    if dot == 0 {
        return Err(errno::Errno::InvalidArgument); // empty namespace
    }
    Ok(())
}

/// Namespace write gate (mirror of Linux xattr_permission, minimal):
/// `user.*` needs write permission on the inode (checked by caller via the
/// plain DAC path — we approximate with MAY_WRITE), `trusted.*` /
/// `security.*` need CAP_SYS_ADMIN, `system.*` (POSIX ACLs) is
/// owner-or-CAP_FOWNER.
/// L3 wiring (sec-r1): `security.capability` specifically requires
/// CAP_SETFCAP (reference cap_inode_setxattr / cap_inode_removexattr in
/// commoncap), not CAP_SYS_ADMIN. Other `security.*` names keep the
/// CAP_SYS_ADMIN gate — a deliberate divergence: this port answers
/// security.selinux reads with a default context for label-carrying
/// images, and their restore-time label writes must keep working as root.
fn may_set(name: &[u8]) -> Result<(), errno::Errno> {
    let ns: &[u8] = &name[..name.iter().position(|&b| b == b'.').unwrap()];
    match ns {
        b"user" => Ok(()),
        b"trusted" => {
            let cred = if let Some(task) = crate::sched::current() {
                task.cred().clone()
            } else {
                crate::process::task::Cred::new_init()
            };
            if crate::security::has_capability(&cred, crate::security::CAP_SYS_ADMIN) {
                Ok(())
            } else {
                Err(errno::Errno::OperationNotPermitted)
            }
        }
        b"security" => {
            let cap = if name == b"security.capability" {
                crate::security::CAP_SETFCAP
            } else {
                crate::security::CAP_SYS_ADMIN
            };
            let cred = if let Some(task) = crate::sched::current() {
                task.cred().clone()
            } else {
                crate::process::task::Cred::new_init()
            };
            if crate::security::has_capability(&cred, cap) {
                Ok(())
            } else {
                Err(errno::Errno::OperationNotPermitted)
            }
        }
        // The two access lists of POSIX are the only names of the
        // namespace (`xattr_permission` leaves them alone, and the
        // filesystem knows no other). Who may set a list is decided
        // where the inode is known: `set_acl`.
        b"system" => {
            if is_acl(name) {
                Ok(())
            } else {
                Err(errno::Errno::OperationNotSupported)
            }
        }
        _ => Err(errno::Errno::OperationNotSupported), // unknown namespace: no handler
    }
}

/// setxattr core. `value`/`name` are kernel copies already validated for
/// length. Flags: XATTR_CREATE (fail EEXIST when present), XATTR_REPLACE
/// (fail ENODATA when absent); both at once is EINVAL. Typed `Errno` on
/// failure (mapped to the ABI at the boundary).
pub fn set(inode: &Inode, name: &[u8], value: &[u8], flags: i32) -> Result<(), errno::Errno> {
    if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 {
        return Err(errno::Errno::InvalidArgument);
    }
    if flags & XATTR_CREATE != 0 && flags & XATTR_REPLACE != 0 {
        return Err(errno::Errno::InvalidArgument);
    }
    if value.len() > XATTR_SIZE_MAX {
        return Err(errno::Errno::ArgumentListTooLong);
    }
    check_name(name)?;
    may_set(name)?;

    // xattr on a non-regular, non-dir inode (fifo / chr / blk / sock / symlink)
    // is EOPNOTSUPP per Linux fs/xattr.c simple_setxattr paths. LTP
    // setxattr02 enumerates these and expects EOPNOTSUPP.
    {
        let mode = inode.mode.bits();
        const S_IFREG: u32 = 0o0100000;
        const S_IFDIR: u32 = 0o0040000;
        const S_IFMT: u32  = 0o0170000;
        let kind = mode & S_IFMT;
        if kind != S_IFREG && kind != S_IFDIR {
            return Err(errno::Errno::OperationNotSupported);
        }
    }

    // Immutable / append-only files (chattr +i, +a). Linux refuses xattr
    // mutation on these (capability CAP_LINUX_IMMUTABLE otherwise). LTP
    // setxattr03 sets both bits via chattr and expects EPERM.
    {
        let ioc = inode.ioc_flags.load(core::sync::atomic::Ordering::Relaxed);
        const FS_IMMUTABLE_FL: u32 = 0x0000_0010;
        const FS_APPEND_FL: u32 = 0x0000_0020;
        if ioc & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 {
            return Err(errno::Errno::OperationNotPermitted);
        }
    }

    // An access list goes its own way (`vfs_set_acl`): the flags of
    // setxattr play no part in it.
    if is_acl(name) {
        return set_acl(inode, name, Some(value));
    }

    // user.* requires write permission on the target (Linux
    // xattr_permission MAY_WRITE gate for the user namespace).
    if name.starts_with(b"user.") {
        if !crate::fs::permission::inode_permission(inode, crate::fs::permission::MAY_WRITE) {
            return Err(errno::Errno::PermissionDenied);
        }
    }

    {
        // XATTR_CREATE fails when the name is there, XATTR_REPLACE when
        // it is not.
        let guard = inode.xattrs.lock();
        let present = guard.as_ref().map(|m| m.contains_key(name)).unwrap_or(false);
        if flags & XATTR_CREATE != 0 && present {
            return Err(errno::Errno::FileExists);
        }
        if flags & XATTR_REPLACE != 0 && !present {
            return Err(errno::Errno::NoData);
        }
    }
    put(inode, name, Some(value));
    Ok(())
}

/// Put an attribute into the map of the inode, or take it out. The
/// parsed access list of the inode follows when the attribute is it.
fn put(inode: &Inode, name: &[u8], value: Option<&[u8]>) {
    let mut guard = inode.xattrs.lock();
    match value {
        Some(v) => {
            guard
                .get_or_insert_with(alloc::collections::BTreeMap::new)
                .insert(name.to_vec(), v.to_vec());
        }
        None => {
            if let Some(map) = guard.as_mut() {
                map.remove(name);
                // Drop the empty map so untouched inodes never pay the
                // locked BTreeMap allocation.
                if map.is_empty() {
                    *guard = None;
                }
            }
        }
    }
    if name == posix_acl::XATTR_ACCESS {
        let list = parse_access(value);
        inode.has_acl.store(list.is_some(), Relaxed);
        *inode.acl_access.lock() = list;
    }
}

/// The parsed access list of a value in the form of the attribute:
/// nothing for a value without an entry or for one that does not read.
fn parse_access(value: Option<&[u8]>) -> Option<List> {
    value
        .and_then(|v| posix_acl::from_xattr(v).ok())
        .filter(|l| !l.is_empty())
        .map(alloc::sync::Arc::from)
}

/// Set or remove one of the two access lists (`set_posix_acl`,
/// `ext4_set_acl` and `posix_acl_update_mode` of the reference). A list
/// without an entry removes it. A list that says no more than the bits
/// of the mode is not kept: the bits of the mode are.
fn set_acl(inode: &Inode, name: &[u8], value: Option<&[u8]>) -> Result<(), errno::Errno> {
    let is_default = name == posix_acl::XATTR_DEFAULT;
    // A file that is not a directory takes no default list. To remove
    // one from it is nothing.
    if is_default && !inode.mode.is_directory() {
        return match value {
            Some(_) => Err(errno::Errno::PermissionDenied),
            None => Ok(()),
        };
    }
    // `may_write_xattr`: an immutable or append-only inode takes no change.
    {
        const FS_IMMUTABLE_FL: u32 = 0x0000_0010;
        const FS_APPEND_FL: u32 = 0x0000_0020;
        if inode.ioc_flags.load(Relaxed) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0 {
            return Err(errno::Errno::OperationNotPermitted);
        }
    }
    if !owner_or_capable(inode, crate::security::CAP_FOWNER) {
        return Err(errno::Errno::OperationNotPermitted);
    }
    let list = match value {
        Some(raw) => {
            let list = posix_acl::from_xattr(raw)?;
            if !list.is_empty() {
                posix_acl::valid(&list)?;
            }
            list
        }
        None => alloc::vec::Vec::new(),
    };
    let mut keep = !list.is_empty();
    let mut mode = inode.mode.bits();
    if !is_default && keep {
        keep = posix_acl::equiv_mode(&list, &mut mode)?;
        // posix_acl_update_mode: the setgid bit goes when the caller is
        // not in the group of the inode and holds no CAP_FSETID.
        let cred = caller();
        let gid = inode.gid.load(Relaxed);
        if cred.fsgid != gid && !cred.groups.contains(&gid)
            && !crate::security::has_capability(&cred, crate::security::CAP_FSETID)
        {
            mode &= !0o2000;
        }
    }
    // A list that says no more than the bits of the mode is taken away;
    // to take away one that is not there is nothing (`ext4_set_acl`).
    // The list first, then the bits of the mode.
    let stored = posix_acl::to_xattr(&list);
    put(inode, name, if keep { Some(&stored) } else { None });
    if !is_default && mode != inode.mode.bits() {
        let rc = inode.op_setattr(setattr_attr::ATTR_MODE, (mode & 0o7777) as u64, 0);
        if rc != 0 {
            return Err(errno::Errno::from_neg_i32(rc));
        }
    }
    Ok(())
}

/// The parsed access list of the inode when it has one, read from its
/// attribute the first time (`get_inode_acl`).
pub fn access_list(inode: &Inode) -> Option<List> {
    if !inode.has_acl.load(Relaxed) {
        return None;
    }
    if let Some(list) = inode.acl_access.lock().clone() {
        return Some(list);
    }
    // The map is read without the lock of the list held: `put` takes
    // the lock of the map first and then the one of the list.
    let value = inode.xattrs.lock().as_ref().and_then(|m| m.get(posix_acl::XATTR_ACCESS).cloned());
    let list = parse_access(value.as_deref());
    *inode.acl_access.lock() = list.clone();
    list
}

/// Read the access list of an inode from the attributes a filesystem
/// put into its map when it made the inode (`ext4_iget` and the cache of
/// the reference).
pub fn load(inode: &Inode) {
    let value = inode.xattrs.lock().as_ref().and_then(|m| m.get(posix_acl::XATTR_ACCESS).cloned());
    if value.is_none() {
        return;
    }
    let list = parse_access(value.as_deref());
    inode.has_acl.store(list.is_some(), Relaxed);
    *inode.acl_access.lock() = list;
}

/// The access list after a change of the mode (`posix_acl_chmod`):
/// the owner, the rest and the mask take the bits of the new mode.
pub fn acl_chmod(inode: &Inode, mode: u32) {
    let Some(mut list) = access_list(inode) else { return };
    let list = alloc::sync::Arc::make_mut(&mut list);
    if posix_acl::chmod_masq(list, mode & 0o7777).is_err() {
        return;
    }
    put(inode, posix_acl::XATTR_ACCESS, Some(&posix_acl::to_xattr(list)));
}

/// The default access list of a directory when it has one.
pub fn default_list(inode: &Inode) -> Option<List> {
    let value = inode.xattrs.lock().as_ref().and_then(|m| m.get(posix_acl::XATTR_DEFAULT).cloned());
    parse_access(value.as_deref())
}

/// The umask of a task for an entry it creates in `dir`
/// (`mode_strip_umask`): none when the directory has a default list,
/// which narrows the mode instead (`acl_create`).
pub fn umask_for(dir: &Inode, umask: u32) -> u32 {
    if default_list(dir).is_some() {
        0
    } else {
        umask
    }
}

/// The umask of a task for an entry it creates under `path`, whose
/// directory is not looked up yet.
pub fn umask_for_path(path: &str, umask: u32) -> u32 {
    if let Ok((parent, _)) = crate::fs::vfs::path_parent_and_name(path) {
        if let Ok(found) = crate::fs::vfs::path_lookup(&parent, 0) {
            if let Some(dir) = &found.inode {
                return umask_for(dir, umask);
            }
        }
    }
    umask
}

/// The lists a new inode takes from its directory (`posix_acl_create`).
#[derive(Default)]
pub struct Inherited {
    /// The access list of the new inode, when it says more than the
    /// bits of its mode.
    pub access: Option<List>,
    /// The default list, for a directory only.
    pub default: Option<List>,
}

impl Inherited {
    pub fn is_empty(&self) -> bool {
        self.access.is_none() && self.default.is_none()
    }
}

/// What an inode created in `dir` with `mode` takes from it
/// (`posix_acl_create` and `posix_acl_create_masq`): a directory without
/// a default list hands nothing, and the umask of the task narrows the
/// mode where it is asked for. With a default list the umask plays no
/// part: the bits of the mode and the owner, the group and the rest of
/// the list are narrowed to each other, `mode` becomes what is left, and
/// the list is kept as the access list of the new inode only when it
/// still names another user or another group, or has a mask. A
/// directory takes the default list as it is. A link takes nothing.
pub fn acl_create(dir: &Inode, mode: &mut u32) -> Result<Inherited, errno::Errno> {
    let mut inherited = Inherited::default();
    let kind = *mode & InodeMode::S_IFMT;
    if kind == InodeMode::S_IFLNK {
        return Ok(inherited);
    }
    let Some(default) = default_list(dir) else {
        return Ok(inherited);
    };
    let mut access: alloc::vec::Vec<Entry> = default.to_vec();
    if posix_acl::create_masq(&mut access, mode)? {
        inherited.access = Some(alloc::sync::Arc::from(access));
    }
    if kind == InodeMode::S_IFDIR {
        inherited.default = Some(default);
    }
    Ok(inherited)
}

/// Give a new inode the lists its directory handed it (`ext4_init_acl`).
pub fn acl_apply(inode: &Inode, inherited: &Inherited) {
    if let Some(list) = &inherited.default {
        put(inode, posix_acl::XATTR_DEFAULT, Some(&posix_acl::to_xattr(list)));
    }
    if let Some(list) = &inherited.access {
        put(inode, posix_acl::XATTR_ACCESS, Some(&posix_acl::to_xattr(list)));
    }
}

/// getxattr core. `out` is the user buffer length (`size == 0` means "query
/// the needed size"). Returns the value length on success.
pub fn get(inode: &Inode, name: &[u8], out: Option<&mut [u8]>) -> Result<usize, errno::Errno> {
    check_name(name)?;

    // trusted.* is read only with CAP_SYS_ADMIN; to the others it is
    // not there (`xattr_permission` answers ENODATA).
    if name.starts_with(b"trusted.") && !crate::security::has_capability(&caller(), crate::security::CAP_SYS_ADMIN) {
        return Err(errno::Errno::NoData);
    }
    // A link has no access list (`vfs_get_acl`).
    if is_acl(name) && inode.mode.is_symlink() {
        return Err(errno::Errno::OperationNotSupported);
    }

    let guard = inode.xattrs.lock();
    let value = match guard.as_ref().and_then(|m| m.get(name)) {
        Some(v) => v,
        None => {
            if name == XATTR_NAME_SELINUX {
                // See DEFAULT_SELINUX_CONTEXT: an SELinux-enabled kernel
                // never fails this read with ENODATA.
                DEFAULT_SELINUX_CONTEXT
            } else {
                return Err(errno::Errno::NoData);
            }
        }
    };
    match out {
        None => Ok(value.len()),
        Some(buf) => {
            if buf.len() < value.len() {
                return Err(errno::Errno::ResultTooLarge);
            }
            buf[..value.len()].copy_from_slice(value);
            Ok(value.len())
        }
    }
}

/// listxattr core. Returns the total serialized length (names + NULs);
/// copies into `out` when given, ERANGE when too small.
pub fn list(inode: &Inode, out: Option<&mut [u8]>) -> Result<usize, errno::Errno> {
    let guard = inode.xattrs.lock();
    let empty;
    let empty_map: &alloc::collections::BTreeMap<Vec<u8>, Vec<u8>> = match guard.as_ref() {
        Some(m) => m,
        None => {
            empty = alloc::collections::BTreeMap::new();
            &empty
        }
    };

    // trusted.* is listed only with CAP_SYS_ADMIN.
    let listed = |k: &&Vec<u8>| {
        !k.starts_with(b"trusted.") || crate::security::has_capability(&caller(), crate::security::CAP_SYS_ADMIN)
    };
    let total: usize = empty_map.keys().filter(listed).map(|k| k.len() + 1).sum();
    if total > XATTR_LIST_MAX {
        return Err(errno::Errno::ArgumentListTooLong);
    }
    match out {
        None => Ok(total),
        Some(buf) => {
            if buf.len() < total {
                return Err(errno::Errno::ResultTooLarge);
            }
            let mut off = 0;
            for k in empty_map.keys().filter(listed) {
                buf[off..off + k.len()].copy_from_slice(k);
                buf[off + k.len()] = 0;
                off += k.len() + 1;
            }
            Ok(total)
        }
    }
}

/// removexattr core. ENODATA when the attribute is absent.
pub fn remove(inode: &Inode, name: &[u8]) -> Result<(), errno::Errno> {
    check_name(name)?;
    may_set(name)?; // same permission gate as set (Linux uses __vfs_setxattr path)

    // An access list goes its own way (`vfs_remove_acl`).
    if is_acl(name) {
        return set_acl(inode, name, None);
    }

    let mut guard = inode.xattrs.lock();
    match guard.as_mut().and_then(|m| m.remove(name)) {
        Some(_) => {
            // Drop the empty map so untouched inodes never pay the lock'd
            // BTreeMap allocation.
            if guard.as_ref().map(|m| m.is_empty()).unwrap_or(false) {
                *guard = None;
            }
            Ok(())
        }
        None => Err(errno::Errno::NoData),
    }
}
