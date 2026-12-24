#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Virtual File System (VFS) core functionality
//!
//! ## Architecture Overview
//!
//! The VFS layer provides a unified interface for all filesystems:
//! - **RootFS**: Memory-backed filesystem for initial root
//! - **ext4**: Block device backed filesystem
//! - **procfs**: Process information filesystem
//! - **devfs**: Device filesystem
//!
//! ## Key Concepts
//!
//! - **inode**: Represents a filesystem object (file, directory, etc.)
//! - **dentry**: Directory entry, caches path lookups
//! - **superblock**: Represents a mounted filesystem
//! - **inode_operations**: Function pointers for filesystem operations
//!
//! ## Path Resolution
//!
//! All paths are resolved through `path_lookup()` which:
//! 1. Normalizes the path (handles . and ..)
//! 2. Resolves relative paths using current working directory
//! 3. Handles mount points
//! 4. Returns a `Path` structure with dentry and mount info

use alloc::vec::Vec;
use alloc::string::String;
use alloc::format;
use alloc::sync::Arc;
use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use core::sync::atomic::Ordering;
use crate::sync::spinlock::Spinlock;

use crate::errno;
use crate::fs::file::{File, FileFlags, FileOps, get_file_fd, close_file_fd, get_file_fd_install};
use crate::fs::inode::{Inode, InodeMode, Ino, INodeOps, VfsDirEntry, setattr_attr};
use crate::fs::dentry::{Dentry, VfsMountInternal};
use crate::fs::mount::MntFlags;
use crate::fs::Stat;
use crate::fs::path::path_normalize;

// ============================================================================
// VFS Core Structures
// ============================================================================

/// VFS lookup flags
pub mod lookup_flags {
    /// Follow symbolic links
    pub const LOOKUP_FOLLOW: u32 = 0x0001;
    /// Must be a directory
    pub const LOOKUP_DIRECTORY: u32 = 0x0002;
    /// Create if doesn't exist
    pub const LOOKUP_CREATE: u32 = 0x0004;
    /// Exclusive create
    pub const LOOKUP_EXCL: u32 = 0x0008;
    /// Don't follow symlinks at the end
    pub const LOOKUP_NO_SYMLINKS: u32 = 0x0010;
}

/// VFS Path structure
///
/// Represents a resolved path with its mount and dentry information.
pub struct VfsPath {
    /// Dentry for this path
    pub dentry: Option<Arc<Dentry>>,
    /// Mount point (vfsmount)
    pub mnt: Option<*const u8>,
    /// Inode if resolved
    pub inode: Option<Arc<Inode>>,
}

/// NAME_MAX (Linux): longest single path component we will ever look up.
pub const NAME_MAX: usize = 255;

/// Coarse-grained VFS namespace mutation lock (review 5.1: O_CREAT two-step
/// race — SMP double-create of the same name).
///
/// Design note (minimal correct scheme): a single global lock serializes the
/// lookup-then-mutate window of directory-modifying operations (create via
/// O_CREAT, mkdir, symlink, link, unlink, rmdir, rename). Per-parent hashing
/// would reduce contention but requires stable parent identity across the
/// dentry/mount walk; until dentries are fully refcount-pinned for the whole
/// operation, a single lock is the only scheme that cannot be defeated by a
/// rename of an ancestor between hash and use. ext4 additionally takes
/// EXT4_BIG_LOCK inside its ops, so mutual exclusion composes.
///
/// This MUST be a sleeping lock, not a Spinlock: the critical section
/// spans the ext4_*_wrapper callbacks, and those take EXT4_BIG_LOCK
/// whose slowpath parks in block I/O under contention. With a Spinlock
/// guard pinning preempt_count != 0 across that window, the sleeper's
/// schedule() is refused by __schedule's preempt discipline and the
/// acquire degenerates into a hot retry loop whose dequeue_if_enqueued
/// hammers the GRQ lock hard enough to starve the other CPU's timer
/// tick (which needs GRQ with IRQs disabled) — the sendmsg02 early-exec
/// machine-wide stall-quiet wedge (2/2 on main c517099, gdb frozen-state:
/// pid sendmsg02 preempt=0x2 inside the contended acquire, CPU1 spinning
/// on GRQ in scheduler_tick). All users are syscall-context directory
/// mutators, so sleeping is legal everywhere this lock is taken.
pub static VFS_MUTATION_LOCK: crate::sync::SleepMutex =
    crate::sync::SleepMutex::new_rt("VFS-MUTATION", false);


impl VfsPath {
    /// Create empty path
    pub fn new() -> Self {
        Self {
            dentry: None,
            mnt: None,
            inode: None,
        }
    }

    /// Create path with inode
    pub fn with_inode(inode: Arc<Inode>) -> Self {
        Self {
            dentry: None,
            mnt: None,
            inode: Some(inode),
        }
    }

    /// Check if path is valid
    pub fn is_valid(&self) -> bool {
        self.inode.is_some()
    }
}

impl Default for VfsPath {
    fn default() -> Self {
        Self::new()
    }
}

/// VFS global state
struct VfsState {
    /// Global VFS root dentry — the top of the dentry tree
    root_dentry: Option<Arc<Dentry>>,
    initialized: bool,
    /// Every live mount descriptor (dentry-tree mounts, not the string
    /// registry) — lets fd/dentry-based code find the mount governing a
    /// dentry WITHOUT reconstructing a path string (build_path() cannot
    /// cross mount boundaries: a mounted fs's root has no parent pointer).
    mounts: Vec<Arc<VfsMountInternal>>,
    /// sc181: chain index — for every live mount, the PURE-PARENT chain of
    /// its mountpoint dentry ([mp, parents..., first parentless dentry])
    /// keys the mount into this map (key = dentry address, `anchor` pins
    /// it). The MS_REC bind clone scan used to walk the WHOLE registry,
    /// climbing parents for every mount (O(registry x depth) per bind,
    /// 10-25 ms and growing with the boot-mount count — ns.rs sc98; sc180
    /// telemetry: sandbox mount phases at 1.7-1.9 s). The index turns the
    /// query into a DFS touching only mounts actually nested under the
    /// bind source (collect_subtree_mounts).
    mount_chain_index: BTreeMap<usize, MountBucket>,
}

/// One chain-index bucket. `anchor` pins the key dentry: without it a
/// freed intermediate chain dentry could have its address reused by a
/// fresh allocation, silently fusing two buckets.
struct MountBucket {
    #[allow(dead_code)] // pins the key address; never dereferenced
    anchor: Arc<Dentry>,
    /// Attach order (push order) — matches the registry Vec's order.
    mounts: Vec<Arc<VfsMountInternal>>,
}

static VFS_STATE: Spinlock<VfsState> = Spinlock::new(VfsState {
    root_dentry: None,
    initialized: false,
    mounts: Vec::new(),
    mount_chain_index: BTreeMap::new(),
});

/// (review-s2b perf) Pinned mirror of `VFS_STATE.root_dentry` for lock-free
/// reads. The root dentry is WRITE-ONCE: only vfs::init() and vfs_mount's
/// ensure-root arm assign the slot (both before any thread can race), and
/// every later "/" overlay (vfs_mount("/"), vfs_move_mount to "/") replaces
/// the root's INODE in place — the dentry object, and therefore the Arc's
/// address, is stable for the kernel's lifetime. The publish installs a
/// deliberately-leaked extra reference, so the object can never be freed
/// while the pointer is readable; same mirror discipline as
/// Dentry::has_mount (the authoritative field stays VFS_STATE.root_dentry).
static VFS_ROOT_PINNED: core::sync::atomic::AtomicPtr<Dentry> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// (review-s2b perf) Publish the root pin. Callers hold VFS_STATE (the
/// serialized writer side of VfsState.root_dentry).
fn vfs_root_publish(root: &Arc<Dentry>) {
    if VFS_ROOT_PINNED
        .load(core::sync::atomic::Ordering::Acquire)
        .is_null()
    {
        // Keep a leaked strong reference: the slot in VFS_STATE also holds
        // one forever, but the pin's guarantee must not depend on it.
        let leaked = Arc::into_raw(Arc::clone(root));
        VFS_ROOT_PINNED.store(leaked as *mut Dentry, core::sync::atomic::Ordering::Release);
    }
}

/// Get the global VFS root dentry.
///
/// (review-s2b perf) Fast path: one Acquire load — the old
/// `VFS_STATE.lock().root_dentry.clone()` paid a global spinlock pair
/// (preempt bookkeeping + CAS) on the prologue of every path walk; the
/// reference kernel's walk-start root read is lock-free (current->fs->root
/// under RCU). Early boot (pin not yet installed) falls back to the
/// authoritative slot under the lock.
pub fn get_vfs_root() -> Option<Arc<Dentry>> {
    let p = VFS_ROOT_PINNED.load(core::sync::atomic::Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: the pointer carries the deliberately-leaked reference
        // installed by vfs_root_publish (never dropped), so the Dentry is
        // alive for the whole read. Building a temporary Arc from it and
        // forgetting the temporary leaves the leaked count untouched; the
        // clone handed out owns its own balanced increment.
        return Some(crate::fs::edges::arc_clone_leak(p as *const Dentry));
    }
    VFS_STATE.lock().root_dentry.clone()
}

/// If `dentry` is a mount point, return the mounted filesystem's root dentry.
/// Otherwise return `dentry` itself.
///
/// (stat-2x lane) Lock-free absence test FIRST: this runs at the START of
/// every path walk (and the ".." hop), and the common case — not a mount
/// point — paid the vfsmount spinlock pair + Option Arc clone on every
/// lookup. The is_mountpoint mirror's protocol (set_mount stores flag
/// first, descriptor second; clear_mount the reverse) makes a transient
/// mismatch no worse than this slow path: the lock decides, and a race
/// that still sees None simply stays on `dentry` exactly like a
/// non-mountpoint.
pub fn follow_mount(dentry: Arc<Dentry>) -> Arc<Dentry> {
    if !dentry.has_mount() {
        return dentry;
    }
    let mount = dentry.get_mount();
    match mount {
        Some(mnt) => mnt.root.clone(),
        None => dentry,
    }
}

/// The newest mount attached at the mountpoint dentry `mp` whose
/// namespace is not below the CURRENT task's (the caller's own lineage:
/// see Dentry::get_mount). A newer attach at a mountpoint replaces the
/// dentry's descriptor and the older mounts keep their registry rows, so
/// the mounts of a mountpoint are in attach order and the last match is
/// the newest.
///
/// A mount is found through its own mountpoint
/// (VfsMountInternal::mountpoint), not through the back-reference of its
/// root: that names the newest bind of the root, so the mount the bind
/// was made from would be found at the bind's mountpoint.
///
/// The candidates come from the chain index bucket of `mp`: every live
/// mount attached at `mp` or below it, in attach order. This runs on each
/// crossing of a mountpoint whose newest mount is hidden from the walker,
/// and the registry scan it replaces grew with the whole mount table.
pub(crate) fn ancestor_mount_at(mp: &Dentry) -> Option<Arc<VfsMountInternal>> {
    let state = VFS_STATE.lock();
    let bucket = state
        .mount_chain_index
        .get(&(mp as *const Dentry as usize))?;
    bucket
        .mounts
        .iter()
        .rev()
        .find(|m| {
            m.mountpoint().is_some_and(|at| core::ptr::eq(at.as_ref(), mp))
                && !crate::process::ns::mount_attached_below(m.owner_ns)
        })
        .cloned()
}

/// The newest mount of `mounts` (the registry, in attach order) attached
/// at the mountpoint dentry `mp`, if any.
fn newest_mount_at(
    mounts: &[Arc<VfsMountInternal>],
    mp: &Dentry,
) -> Option<Arc<VfsMountInternal>> {
    mounts
        .iter()
        .rev()
        .find(|m| m.mountpoint().is_some_and(|at| core::ptr::eq(at.as_ref(), mp)))
        .cloned()
}

/// Mount flags governing an ABSOLUTE dentry-tree path: walk the components
/// crossing mount points (exactly like lookups do) and remember the flags of
/// the LAST mount crossed. None = never left the root filesystem.
///
/// This is the EROFS enforcement hook: after `mount(2)` with
/// MS_REMOUNT|MS_RDONLY every modifying operation inside that subtree must
/// fail EROFS (LTP access04/creat06/unlink09/... needs_rofs family).
pub fn mount_flags_for_path(abs_path: &str) -> Option<crate::fs::mount::MntFlags> {
    let vfs_root = VFS_STATE.lock().root_dentry.clone()?;
    let mut current = vfs_root;
    let mut flags: Option<crate::fs::mount::MntFlags> = None;
    for component in abs_path.split('/').filter(|s| !s.is_empty()) {
        if let Some(mnt) = current.get_mount() {
            flags = Some(*mnt.flags.lock());
            current = mnt.root.clone();
        }
        // A component may not exist yet (creat/mkdir paths) or may not be in
        // the dentry cache — the governing mount is the last one crossed.
        match current.lookup_child(component) {
            Some(c) => current = c,
            None => return flags,
        }
    }
    // A trailing mountpoint (e.g. the mntpoint directory itself) also
    // crosses into the mounted fs.
    if let Some(mnt) = current.get_mount() {
        flags = Some(*mnt.flags.lock());
    }
    flags
}

/// True when the absolute path lives on a mount currently flagged read-only.
/// (perf-gap-hunt) Empty-registry fast gate: dentry vfsmount stamps and the
/// mount registry are updated in lockstep at every mount/umount site, so an
/// empty registry implies the component walk below could never cross a
/// mount — its verdict is `None` (not readonly) by construction.  On
/// mountless rigs (lmbench/pbench probes, single-rootfs boots) every write
/// open / creat / mkdir / rmdir / unlink previously paid a full component
/// dentry walk here just to learn there is no read-only mount; now they pay
/// one registry probe.  Rigs with mounts keep the exact walk semantics.
pub fn path_on_readonly_mount(abs_path: &str) -> bool {
    if VFS_STATE.lock().mounts.is_empty() {
        return false;
    }
    mount_flags_for_path(abs_path)
        .map(|f| f.is_readonly())
        .unwrap_or(false)
}

/// True when the FILE's filesystem is currently flagged read-only. Resolves
/// the mount by the fd's dentry (climb to the fs root, match against the
/// mount registry) — `build_path()` cannot be used: a mounted fs's root
/// dentry has no parent, so paths of files inside a mount come out as
/// "/file" (LTP fchmod06/fchown04 saw EPERM instead of EROFS).
pub fn file_on_readonly_mount(file: &crate::fs::File) -> bool {
    // SAFETY: dentry is written once at open time and never mutated.
    let dentry_opt = file.get_dentry().cloned();
    dentry_opt
        .map(|d| dentry_on_readonly_mount(&d))
        .unwrap_or(false)
}

/// Mount-readonly check for a dentry: climb to the top of its filesystem
/// (parent chain) and match that root dentry against the mount registry.
pub fn dentry_on_readonly_mount(dentry: &Arc<Dentry>) -> bool {
    let mut cur = dentry.clone();
    loop {
        let parent = cur.parent.lock().clone();
        match parent {
            Some(p) => cur = p,
            None => break,
        }
    }
    // cur is a filesystem root; is it the root of a registered mount?
    let state = VFS_STATE.lock();
    for mnt in state.mounts.iter() {
        if Arc::ptr_eq(&mnt.root, &cur) {
            return mnt.flags.lock().is_readonly();
        }
    }
    false
}

/// EROFS guard shared by the mutating vfs_* entry points (Linux mnt_want_write):
/// every create/delete/rename/attr-change inside a MS_RDONLY mount fails
/// before touching the filesystem (LTP needs_rofs family: unlink09, rmdir02,
/// mkdir03, link08, chmod06, chown04, utimes01, ...).
fn check_not_readonly(pathname: &str) -> Result<(), i32> {
    if path_on_readonly_mount(pathname) {
        return Err(errno::Errno::ReadOnlyFileSystem.as_neg_i32());
    }
    Ok(())
}

/// May the CURRENT task re-flag this mount? Linux unshare(CLONE_NEWNS)
/// clones the mount tree, so a namespace child's MS_REMOUNT re-flags ITS
/// copy only; Rux attaches one shared VfsMountInternal per dentry, so
/// without this gate the executor's ProtectSystem=strict pass
/// (bind_remount_recursive over every mount under / — /, /dev, /dev/pts,
/// ... — mount(NULL, "/proc/self/fd/N", MS_BIND|MS_REMOUNT|MS_RDONLY))
/// read-only-flagged the MAIN namespace's mounts: /dev and /run went
/// EROFS, journald died 209/STDOUT at open("/dev/null") (ub2404,
/// 2026-11-15). Rule: the init namespace re-flags anything (remount-fs,
/// LTP rofs); a private namespace only the mounts ATTACHED inside it
/// (ns_track_vfsmount) — a re-flag of an inherited mount reports success
/// without the global flag change (the sandbox is weaker, the system
/// stays writable — the contained trade for the un-cloned ns model).
fn ns_may_reflag(mnt: &Arc<VfsMountInternal>) -> bool {
    if crate::process::ns::in_init_mnt_ns() {
        return true;
    }
    let ns = crate::process::ns::current_mnt_ns();
    let tracked = ns.vfs_mounts.lock();
    tracked.iter().any(|m| Arc::ptr_eq(m, mnt))
}

/// Apply new mount flags to a VfsMountInternal, keeping the ext4 op-layer
/// ro latch in sync (shared by the path-walk and dentry-direct remount
/// entry points — see vfs_remount/vfs_remount_dentry for the callers).
fn apply_mnt_flags(
    mnt: &Arc<VfsMountInternal>,
    new_flags: crate::fs::mount::MntFlags,
) {
    *mnt.flags.lock() = new_flags;
    // The ext4 op-layer ro latch is PER FILESYSTEM INSTANCE, and a bind
    // copy SHARES the instance with the original mount (mnt.root is the
    // same inode). Only the init mount namespace may close/open the
    // instance-wide latch: a private namespace re-flagging its own
    // ns-attached bind copy RO (gdm-hunt, 2026-11-16: the 24.04
    // executor's `mount-rootfs` bind re-flag, MS_BIND|MS_REMOUNT|
    // MS_RDONLY) must not read-only the real filesystem for everyone
    // else — logind's StateDirectory mkdir, gdm's `2>/var/gdm-err.txt`
    // and the PrivateTmp setup all died EROFS from exactly that leak.
    // The sandbox itself keeps its RO enforcement inside the namespace
    // through the per-mount mnt.flags guard (path_on_readonly_mount).
    if !crate::process::ns::in_init_mnt_ns() {
        return;
    }
    // Keep the underlying ext4's own ro latch in sync — its
    // op-layer EROFS guard reads fs.read_only (sc21), so a
    // remount,rw must reopen writes and remount,ro close them
    // at the fs layer too. A metadata_csum image stays
    // read-only regardless (mount-time downgrade policy: the
    // write path does not maintain checksums).
    if let Some(root_inode) = mnt.root.get_inode() {
        if let Some(ops) = root_inode.ops {
            if core::ptr::eq(
                ops as *const _,
                &crate::fs::ext4::EXT4_INODE_OPS as *const _,
            ) {
                if let Some(p) = root_inode.private_data {
                    // the fs instance lives for the mount;
                    // read_only is a plain bool whose only writers
                    // are mount setup and this remount path.
                    let forced_ro = crate::fs::edges::raw_ref(
                        p as *const crate::fs::ext4::Ext4FileSystem,
                    )
                    .metadata_csum;
                    crate::fs::edges::raw_mut(p as *mut crate::fs::ext4::Ext4FileSystem)
                        .read_only = new_flags.is_readonly() || forced_ro;
                }
            }
        }
    }
}

/// Remount by RESOLVED DENTRY — the mount(2) MS_REMOUNT|MS_BIND shape
/// systemd v255 uses for every sandbox re-flag: the target arrives as a
/// /proc/self/fd/N magic link, which the syscall layer already resolved
/// to the referent dentry. Linux do_remount re-flags the mount that
/// COVERS the looked-up path in the CALLER's namespace — not "whatever
/// mount a global string walk happens to find under a dcache alias".
/// The string walk (vfs_remount) is wrong for this shape in two ways:
/// the fd's referent often lives under a bind mount whose canonical
/// dcache path is a DIFFERENT alias (the global walk then flags an
/// unrelated topmost mount — an ns child's RO re-flag could read-only a
/// mount in the MAIN namespace: the ub2404 journald 209/STDOUT
/// regression, /dev+/run EROFS, 2026-11-15), and the global root dentry
/// carries no mount descriptor at all (remount of "/" returned EINVAL
/// and killed every ProtectSystem=yes spawn).
///
/// Semantics here: re-flag the topmost mount AT the dentry; if the
/// dentry is not a mountpoint, climb to the nearest ancestor mountpoint
/// (the covering mount — same rule as vfs_remount's crossed-mount arm).
/// Reaching the global root without a mount: Ok(()) — Linux would
/// re-flag the root mount (which Rux models as root-inode replacement,
/// with no flag object); the spawn must proceed, the weaker sandbox is
/// the contained cost.
pub fn vfs_remount_dentry(
    dentry: &Arc<Dentry>,
    new_flags: crate::fs::mount::MntFlags,
) -> Result<(), i32> {
    let mut cur = dentry.clone();
    let root = VFS_STATE.lock().root_dentry.clone();
    loop {
        if let Some(mnt) = cur.get_mount() {
            if ns_may_reflag(&mnt) {
                apply_mnt_flags(&mnt, new_flags);
            }
            return Ok(());
        }
        if let Some(r) = root.as_ref() {
            if Arc::ptr_eq(&cur, r) {
                // The global root: no mount descriptor exists (root
                // mounts are inode-replacement). Linux re-flags the
                // root mount here; accept without a global flag change
                // so namespace-using spawns do not die EINVAL.
                return Ok(());
            }
        }
        let parent = cur.parent.lock().clone();
        match parent {
            Some(p) => cur = p,
            None => {
                // A mounted filesystem's root without a mountpoint
                // back-hop (unreachable via normal path walks — set at
                // attach time); treat as the root case above.
                match cur.mountpoint_dentry() {
                    Some(p) => cur = p,
                    None => return Ok(()),
                }
            }
        }
    }
}

/// Update the flags of the mount attached at `mountpoint` (mount(2) with
/// MS_REMOUNT). Returns Ok(()) when a mount was found and updated,
/// Err(EINVAL) when the path is not a mount point.
pub fn vfs_remount(mountpoint: &str, new_flags: crate::fs::mount::MntFlags) -> Result<(), i32> {
    // Caller-relative discipline (same as vfs_attach_mount_at / vfs_mount):
    // a task virtually switch-rooted into its namespace's crafted root
    // (vfs_virtual_switch_root) or chrooted remounts paths AS IT SEES
    // THEM — "/dev" is the crafted clone's /dev, not the global mount.
    // Without this, a namespace child's ProtectSystem/ProtectKernel*
    // read-only flips landed on the GLOBAL mounts (serial-155614:
    // generators' namespace left the global /dev read-only and every
    // later mknod/mkdir under it EROFS'd).
    let owned_mp;
    let mountpoint = {
        let root = get_process_root();
        if root != "/" && mountpoint.starts_with('/') {
            let joined = format!("{}{}", root.trim_end_matches('/'), mountpoint);
            owned_mp = path_normalize(&joined);
            owned_mp.as_str()
        } else {
            mountpoint
        }
    };
    let vfs_root = VFS_STATE.lock().root_dentry.clone()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    let mut current = vfs_root;
    let mut crossed: Option<alloc::sync::Arc<VfsMountInternal>> = None;
    for component in mountpoint.split('/').filter(|s| !s.is_empty()) {
        if let Some(mnt) = current.get_mount() {
            crossed = Some(mnt.clone());
            current = mnt.root.clone();
        }
        current = match current.lookup_child(component) {
            Some(c) => c,
            None => return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32()),
        };
    }
    // The TOPMOST mount covering the path wins: a mount attached AT the
    // terminal dentry (a bind of a FILE, e.g. systemd's ProtectHostname
    // step mount(NULL, /proc/sys/kernel/domainname, MS_BIND|MS_REMOUNT|
    // MS_RDONLY)) shadows whatever mount was crossed on the way down.
    // The old walk only consulted the terminal dentry when NO mount had
    // been crossed, so the remount flags landed on the ENCLOSING mount
    // (the whole procfs) instead of the bind. Linux __do_loopback/
    // do_remount semantics: flags apply to the last-mounted covering
    // mount of the path.
    let found = current.get_mount().or(crossed);
    match found {
        Some(mnt) => {
            if ns_may_reflag(&mnt) {
                apply_mnt_flags(&mnt, new_flags);
            }
            Ok(())
        }
        // The path sits on the root filesystem (no mount object covers
        // it — the global root mount is inode-replacement and carries no
        // VfsMountInternal to flag). Linux do_remount re-flags the
        // mount COVERING the path (the parent filesystem here); this
        // design has no flag object for it, so — exactly like
        // vfs_remount_dentry's root case above — accept the remount
        // with no flag change. Returning EINVAL here killed every
        // namespace-sandbox setup that remounts a non-mountpoint
        // read-only: systemd's ProtectSystem=strict re-flags "/", and
        // StateDirectory preparation re-flags "/var/lib" — both EINVAL
        // made accounts-daemon die 238/STATE_DIRECTORY, its dbus
        // activation then timed out, and gdm3 exited 1 before ever
        // spawning Xorg (ub2404, 2026-12-04).
        None => Ok(()),
    }
}

/// Shallow dentry-tree walk (root → components) crossing mount points.
///
/// Unlike `path_lookup()` this does no path normalization, DAC checks,
/// negative-dentry handling, or icache refreshes — it only follows cached
/// child dentries. Intended for kernel-internal cache maintenance (e.g.
/// evicting a stale /dev/pts/N dentry after a dynamic node is created or
/// removed) that runs NESTED INSIDE a deep syscall path: a nested full
/// `path_lookup()` there multiplies the debug-build frame depth, and the
/// scheduler's TICK-CANARY (sched.rs, r18-3) already diagnosed such nested
/// chains as spilling past the bottom of the 64KB kernel stack into the
/// adjacent heap page — zeroing whatever object lives there.
pub fn shallow_dentry_walk(components: &[&str]) -> Option<Arc<Dentry>> {
    let mut current = follow_mount(get_vfs_root()?);
    for component in components {
        if *component == "/" || component.is_empty() {
            continue;
        }
        current = follow_mount(current.lookup_child(component)?);
    }
    Some(current)
}

/// Mount a filesystem at the given path, building the dentry tree.
///
/// This replaces the old `mount_at()` string-based routing with dentry tree
/// construction. The dentry tree allows `path_lookup()` to walk the tree
/// and cross mount points via `follow_mount()`.
///
/// Returns the mounted filesystem's fresh root dentry (so recursive bind
/// clones can attach INSIDE it), or None for the "/" overlay special case.
pub fn vfs_mount(
    mountpoint: &str,
    root_inode: Arc<Inode>,
    mnt_flags: MntFlags,
) -> Option<Arc<Dentry>> {
    // Namespace discipline (sc36): attach at the mountpoint AS THE
    // CALLER SEES IT. path_lookup prefixes absolute paths with the
    // task root, but this walk started at the GLOBAL root — a
    // prefixed process (appspawn child inside the system sandbox)
    // binding /mnt/sandbox/0/<pkg>/dev attached the mount on the
    // direct-global dentry side, while every later lookup walked the
    // through-sandbox-prefix side: two dentry trees over the same
    // tmpfs nodes, mounts visible from one side only. Post-pivot
    // /dev/null resolved to the bare tmpfs dir and the spawn child
    // died at appspawn_common.c:350 (sc33-sc36). Prepend the task root
    // exactly like make_absolute_rooted; kernel threads and early boot
    // (root "/") are unchanged.
    let owned_mountpoint;
    let mountpoint = {
        let root = get_process_root();
        if root != "/" && mountpoint.starts_with('/') {
            owned_mountpoint = format!("{}{}", root.trim_end_matches('/'), mountpoint);
            owned_mountpoint.as_str()
        } else {
            mountpoint
        }
    };
    let mut state = VFS_STATE.lock();

    // Ensure VFS root dentry exists
    let vfs_root = match state.root_dentry.clone() {
        Some(d) => d,
        None => {
            let d = Arc::new(Dentry::new(String::from("/")));
            d.set_hashed();
            state.root_dentry = Some(d.clone());
            vfs_root_publish(&d);
            d
        }
    };

    // Create the mounted filesystem's root dentry
    let mounted_root = Arc::new(Dentry::new(String::from("/")));
    mounted_root.set_inode(root_inode);
    mounted_root.set_hashed();

    // Walk from VFS root to the mount point, creating intermediate dentries
    // Special case: mounting at "/" means we overlay the VFS root's inode.
    // We do NOT set a VfsMountInternal here because that would cause follow_mount
    // to jump to a new dentry without children. Instead, we directly replace the
    // root dentry's inode, so children (proc, dev, etc.) remain accessible.
    if mountpoint == "/" {
        vfs_root.set_inode(mounted_root.get_inode().unwrap());
        return None;
    }

    // For non-root mountpoints (e.g., "/dev", "/proc"), walk from VFS root
    let components: Vec<&str> = mountpoint
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    let mut current = vfs_root.clone();
    current = follow_mount(current);

    for (i, component) in components.iter().enumerate() {
        let is_last = i == components.len() - 1;
        let name = String::from(*component);

        if is_last {
            // This is the mount point — create/replace the dentry and attach mount
            let child = match current.lookup_child(&name) {
                Some(existing) => existing,
                None => {
                    let d = Arc::new(Dentry::new(name.clone()));
                    d.set_parent(current.clone());
                    current.add_child(name.clone(), d.clone());
                    d
                }
            };

            // Create mount descriptor
            let mnt_desc = Arc::new(VfsMountInternal::new(mounted_root.clone(), mnt_flags));
            child.set_mount(mnt_desc.clone());
            state.mounts.push(mnt_desc.clone());
            // sc181: index the mount under its mountpoint's parent chain
            // (MS_REC clone scan — see collect_subtree_mounts).
            mount_index_insert(&mut state, &mnt_desc, &child);
            // Mountpoint back-reference: dentries inside the mount climb
            // parent==None at the mount root and must hop to THIS
            // mountpoint dentry to carry the prefix (build_path_rooted).
            // The hop existed but was never wired here — every path
            // built from a dentry inside a mount was mount-relative
            // (/dev/dri reported "/dri"), so dirfd-relative openat
            // resolved "/dri" → ENOENT: OH's composer VDI
            // (FindAndOpenKmsCard) readdir'd /dev/dri fine but its
            // openat(dirfd, "card0") failed silently, the DRM chain saw
            // "can't open drm card device", zero displays, and the whole
            // graphics stack ran screen-less (rs-egl r3-r8).
            mounted_root.set_mountpoint_back(child.clone());
            mnt_desc.set_mountpoint(&child);
            // sc98: remember the mount in the CALLER's namespace so a dying
            // private namespace (killed appspawn children) unmounts it
            // instead of leaking it into the shared tree forever — see
            // MountNamespace::vfs_mounts. MUST run AFTER dropping VFS_STATE:
            // the lazy init_mnt_ns() inside current_mnt_ns() reaches
            // get_vfs_root() → VFS_STATE.lock() — self-deadlock under the
            // guard held here (sc98 first-boot DEADLOCK).
            drop(state);
            crate::process::ns::ns_track_vfsmount(mnt_desc);
            return Some(mounted_root);
        } else {
            // Intermediate component — create if not exists
            let child = match current.lookup_child(&name) {
                Some(existing) => follow_mount(existing),
                None => {
                    let d = Arc::new(Dentry::new(name.clone()));
                    d.set_parent(current.clone());
                    current.add_child(name.clone(), d.clone());
                    d
                }
            };
            current = child;
        }
    }
    // Unreachable for non-empty component lists; an empty mountpoint
    // string ("", "//") attaches nothing.
    None
}

// ============================================================================
// Filesystem Type Enumeration
// ============================================================================

/// Is `d` inside the filesystem tree mounted at `mnt_root`? Identity climb
/// through parent links; at a filesystem root the covered mountpoint
/// dentry (mountpoint back-ref) is entered so files in SUBMOUNTS of the
/// tested mount also report busy. The iteration cap bounds malformed
/// back-ref cycles.
fn dentry_in_mount_subtree(d: &Arc<Dentry>, mnt_root: &Arc<Dentry>) -> bool {
    let mut cur = d.clone();
    for _ in 0..128 {
        if Arc::ptr_eq(&cur, mnt_root) {
            return true;
        }
        // Bind the climb hop to a local so the parent-spinlock guard (a
        // temporary borrowed from `cur`) is released before the
        // reassignment.
        let next = { cur.parent.lock().clone() };
        match next {
            Some(p) => cur = p,
            None => {
                let hop = cur.mountpoint_dentry();
                match hop {
                    Some(mp) if !Arc::ptr_eq(&mp, &cur) => cur = mp,
                    _ => return false,
                }
            }
        }
    }
    false
}

/// Would detaching the mount at `mnt_root` strand live users? Linux's
/// propagate_mount_busy() refuses a plain umount while references beyond
/// the walk's own exist; the reference sources modeled here are the ones
/// userspace actually trips over: open file descriptions on any task whose
/// dentry lies inside the mount (umount02 holds an fd on `mntpoint/file`),
/// and any task whose cwd or chroot lies inside it. MNT_DETACH skips this
/// check entirely (lazy unmount — the references keep working until they
/// close).
fn mount_is_busy(mnt_root: &Arc<Dentry>) -> bool {
    use core::sync::atomic::{AtomicBool, Ordering};

    let busy = AtomicBool::new(false);
    // SAFETY: the pid-hash walk holds the bucket lock for each task (it
    // cannot be freed mid-callback); we only take non-sleeping locks
    // (fdtable entry lock, dentry parent spinlocks, FsStruct rwlocks).
    crate::sched::for_each_task(|t| {
        if busy.load(Ordering::Relaxed) {
            return;
        }
        let task =  &*t ;
        // Open descriptors: any file whose dentry sits in the subtree.
        if let Some(fdtable) = task.try_fdtable() {
            fdtable.for_each_file(|_fd, file| {
                // dentry is write-once at open time (get_dentry doc).
                if let Some(d) = file.get_dentry() {
                    if dentry_in_mount_subtree(d, mnt_root) {
                        busy.store(true, Ordering::Relaxed);
                    }
                }
            });
        }
        if busy.load(Ordering::Relaxed) {
            return;
        }
        // cwd / chroot dentries pin the mount the same way.
        if let Some(fs) = task.fs_arc() {
            if let Some(pwd) = fs.cwd_dentry() {
                if dentry_in_mount_subtree(&pwd, mnt_root) {
                    busy.store(true, Ordering::Relaxed);
                    return;
                }
            }
            if let Some(root) = fs.root_dentry() {
                if dentry_in_mount_subtree(&root, mnt_root) {
                    busy.store(true, Ordering::Relaxed);
                }
            }
        }
    });
    busy.load(Ordering::Relaxed)
}

/// The durability sequence shared by sync(2) and umount(2) (data-integrity
/// lane, 2026-11-11 for sync; umount hookup 2026-11-16): drain dirty
/// page-cache frames into the ext4 write path, write the flushed files'
/// DATA blocks first and their inode-table blocks last (ordered data —
/// the metadata must never claim data the device has not received), then
/// drain the buffer cache and persist the device's volatile cache.
///
/// umount(2) needs this for the same reason sync(2) does: the reference
/// umount writes the filesystem out before dropping the mount, and a
/// dirty page left behind at detach was only reachable through the DEAD
/// mount's fs instance afterwards — LTP umount2_01's MNT_DETACH case
/// wrote 26 bytes through an fd on the mounted fs, lazy-unmounted,
/// remounted the same device, and read EOF: the bytes lived in the old
/// instance's dirty page-cache frames and never reached the device.
///
/// Returns Err(EIO) only when the final device-cache persist fails (the
/// sync(2) contract); umount callers treat that as best-effort.
pub fn sync_dirty_filesystems() -> Result<(), i32> {
    // Delayed allocation (2026-11): buffered write(2) leaves data ONLY in
    // dirty page-cache frames — drain them into the ext4 write path (and
    // thus the buffer cache) BEFORE syncing the buffer cache, or the sync
    // would persist nothing of every un-fsynced write.
    //
    // The drain returns the (fs, inode) targets it flushed: their DATA
    // blocks must reach the device BEFORE the inode-table blocks that
    // describe them (ordered data), or a crash in between leaves a file
    // that claims 8 MB of data the device never received.
    let flushed_targets = crate::fs::page_cache::get_page_cache().flush_all_dirty();
    // ORDERED DATA: the flushed files' DATA blocks first. The plain
    // buffer-cache drain below writes every dirty buffer in HASH ORDER —
    // the inode-table block (the file's new size) could reach the device
    // BEFORE the data blocks it describes, and a crash in between leaves
    // a file that claims 8 MB of data the device never received
    // (measured: the fiE3 crash-window boot — full size, full extent
    // map, ~35 % of the data). The data goes first; the metadata last.
    let _ = crate::fs::ext4::sync_flushed_data(&flushed_targets);
    // Flush all buffer cache
    let _ = crate::fs::bio::sync_buffers();
    // INODE-TABLE BLOCKS (data-integrity lane, 2026-11-11): the size the
    // flushed files just learned lives in their inode-table blocks.
    // fsync has always synced that block explicitly (ext4_sync_file_inner
    // bakes the inode-table block + sync_dirty_buffer); sync(2) had NO
    // equivalent, so the block stayed dirty in the buffer cache and a
    // crash right after sync() returned left every synced file at its
    // creation size (0 bytes, md5-of-empty) with its data blocks already
    // on the device. Synced AFTER the buffer-cache drain above, so the
    // metadata lands after the data it describes (ordered data).
    let _ = crate::fs::ext4::sync_inode_tables(&flushed_targets);
    // And persist the disk's volatile cache (see sys_fsync).
    crate::drivers::virtio::flush_pci_blk().map(|_| ()).map_err(|_| -(errno::constants::EIO))
}

/// Unmount a filesystem from the dentry tree.
///
/// Removes the mount point dentry (and its `VfsMountInternal`) from the parent.
/// The root "/" cannot be unmounted.
///
/// `lazy` is MNT_DETACH: skip the busy check (the reference's do_umount
/// detaches unconditionally under MNT_DETACH) and keep going.
/// `nofollow` is UMOUNT_NOFOLLOW: resolve the target WITHOUT following a
/// final symlink (Linux umount walks with LOOKUP_MOUNTPOINT — the
/// umount2("symlink", UMOUNT_NOFOLLOW) of LTP umount2_02 must see the
/// link itself and answer EINVAL, not unmount through it).
pub fn vfs_umount(mountpoint: &str, lazy: bool, nofollow: bool) -> Result<(), i32> {
    if mountpoint == "/" || mountpoint.is_empty() {
        return Err(errno::Errno::DeviceOrResourceBusy.as_neg_i32());
    }

    // Linux path_umount(): user_path_at resolves the target FIRST —
    // resolution failures (ENOENT / ENOTDIR / ENAMETOOLONG / EACCES)
    // propagate directly, and EINVAL ("not a mountpoint") is only for a
    // path that RESOLVES but is not a mount root (LTP umount02 "Directory
    // not found" expects ENOENT; the old parent-split arm answered EINVAL
    // for the missing child).
    let lookup_flags = if nofollow { LOOKUP_NOFOLLOW } else { 0 };
    let target_vpath = path_lookup(mountpoint, lookup_flags)?;
    let mnt_root = target_vpath.dentry
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    // path_lookup crossed INTO the mount: a mount root dentry carries the
    // mountpoint back-reference to the covered dentry. A plain directory
    // (or file) has none → EINVAL, exactly the reference's
    // `path.dentry != path.mnt->mnt_root` arm.
    let child = mnt_root
        .mountpoint_dentry()
        .ok_or(errno::Errno::InvalidArgument.as_neg_i32())?;
    let mnt = child
        .get_mount()
        .ok_or(errno::Errno::InvalidArgument.as_neg_i32())?;

    // EBUSY: without MNT_DETACH, live users pin the mount (see
    // mount_is_busy). Linux checks this in do_umount AFTER the
    // mountpoint checks — EINVAL still wins for a non-mountpoint.
    if !lazy && mount_is_busy(&mnt_root) {
        return Err(errno::Errno::DeviceOrResourceBusy.as_neg_i32());
    }

    // Detach the mount but KEEP the mountpoint dentry: Linux umount leaves
    // the covered directory in place (the underlying dir "re-appears").
    // Removing the dentry made the mountpoint itself vanish — a later mount
    // at the same target failed ENOENT (LTP chdir01's per-filesystem
    // iteration 2: "Cannot resolve the absolute path of mntpoint").
    let name = child.get_name();
    let parent_dentry = { child.parent.lock().clone() }
        .ok_or(errno::Errno::InvalidArgument.as_neg_i32())?;
    {
        let mut state = VFS_STATE.lock();
        state.mounts.retain(|m| !Arc::ptr_eq(m, &mnt));
        // sc181: drop from the chain index BEFORE the mountpoint back-ref
        // is cleared below (the chain is recomputed from the mountpoint).
        mount_index_remove(&mut state, &mnt, &child);
    }
    // Drop the mountpoint back-reference with the mount (see vfs_mount).
    // take_mount also clears the lock-free presence mirror (perf-path).
    mnt.root.clear_mountpoint_back();
    child.take_mount();
    // A mount stacked over an older one at the same mountpoint: the
    // older one is exposed again, as the reference's umount does with
    // the covered mount (and vfs_umount_object does when a namespace
    // dies). Without it the older mount stayed in the registry,
    // unreachable: a service's private tmpfs over a mountpoint of the
    // system left the system without that mount once the service
    // unmounted.
    let mut stacked = false;
    {
        let state = VFS_STATE.lock();
        if let Some(under) = newest_mount_at(&state.mounts, &child) {
            *child.vfsmount.lock() = Some(under);
            child.set_mount_flag(true);
            stacked = true;
        }
    }
    if !stacked && child.get_inode().is_none() {
        // A mount whose mountpoint DENTRY it created itself (vfs_mount's
        // bare-dentry arm — boot-time /proc, /sys, ... never went through
        // a path_lookup first) leaves an INODE-LESS dentry behind after
        // the unmount: the walk's dcache hit then reads it as a NEGATIVE
        // entry and every lookup of the mountpoint fails ENOENT
        // (systemd's mount_private_apivfs umounts /proc and MS_MOVEs a
        // fresh instance onto it: status 226/NAMESPACE, udevd restart
        // loop). Drop such dentries from the parent: the next walk
        // re-resolves the name against the underlying filesystem and the
        // covered directory "re-appears" like the reference's umount.
        // Dentries that DO carry an inode are kept as-is — removing
        // those broke LTP chdir01's remount-at-same-target.
        parent_dentry.remove_child(&name);
    }
    // Write the filesystem out before reporting success — the reference's
    // umount syncs the superblock (see sync_dirty_filesystems for the
    // data-loss case). MNT_DETACH included: the detached instance keeps
    // serving its open fds, but nothing else will ever flush its dirty
    // pages, and a remount of the same device reads the DEVICE, not the
    // dead mount's page cache. Best-effort: an EIO from the final device
    // cache persist does not fail an otherwise-complete unmount.
    let _ = sync_dirty_filesystems();
    inotify_instance_detached(&mnt);
    Ok(())
}

/// A mount just left the registry. When no other mount of the same
/// filesystem instance is attached any more (a bind mount still attached
/// keeps it, as the reference's superblock stays alive), the inotify
/// watches on that instance are told the filesystem went away
/// (IN_UNMOUNT, IN_IGNORED) and are dropped, as the reference's
/// fsnotify_unmount_inodes does when the superblock shuts down.
fn inotify_instance_detached(mnt: &Arc<VfsMountInternal>) {
    let fs_id = match mnt.root.get_inode() {
        Some(i) => i.fs_id,
        None => return,
    };
    let still_mounted = {
        let state = VFS_STATE.lock();
        state
            .mounts
            .iter()
            .any(|m| m.root.get_inode().is_some_and(|i| i.fs_id == fs_id))
    };
    if !still_mounted {
        crate::fs::inotify::notify_unmount(fs_id);
    }
}

/// sc98: detach one known mount OBJECT (namespace-teardown path —
/// MountNamespace::Drop). Unlike vfs_umount this takes no path: the
/// mountpoint dentry is recovered from the mount's own back-reference.
/// The mount is only detached when it is STILL the live mount at its
/// mountpoint — a newer mount stacked on the same dentry replaced it and
/// owns the slot (the shadowed mount just leaves the registry).
pub fn vfs_umount_object(mnt: &Arc<VfsMountInternal>) {
    let Some(mp) = mnt.mountpoint() else {
        // Never attached via vfs_mount (mount-at-"/" overlays the root
        // inode instead) or already torn down: just drop the registry row.
        let mut state = VFS_STATE.lock();
        state.mounts.retain(|m| !Arc::ptr_eq(m, mnt));
        drop(state);
        inotify_instance_detached(mnt);
        return;
    };
    {
        let mut cur = mp.vfsmount.lock();
        if let Some(top) = cur.as_ref() {
            if !Arc::ptr_eq(top, mnt) {
                // Shadowed by a newer mount at the same mountpoint: detach
                // from the registry AND the chain index. The old code kept
                // the index row on purpose (the DFS still reached this
                // mount's subtree), but that left STALE rows behind after
                // the mount left the registry: every MS_REC clone walk
                // (collect_subtree_mounts iterates the INDEX, not the
                // registry) then cloned these dead mounts into each new
                // namespace — a compounding multiplier (ub2404: registry
                // grew to 4258 mounts in minutes; each polluted clone
                // attached stale subtrees over live paths, and later
                // executors found /var/lib gone — the accounts-daemon
                // STATE_DIRECTORY ENOENT that blocks the gdm greeter).
                // A dying mount's subtree is unmounted by its own
                // namespace Drop iterations (iter().rev() ordering).
                drop(cur);
                let mut state = VFS_STATE.lock();
                state.mounts.retain(|m| !Arc::ptr_eq(m, mnt));
                mount_index_remove(&mut state, mnt, &mp);
                drop(state);
                inotify_instance_detached(mnt);
                return;
            }
            *cur = None;
        }
        // (perf-path lane) keep the lock-free presence mirror in step.
        mp.set_mount_flag(cur.is_some());
    }
    let mut state = VFS_STATE.lock();
    state.mounts.retain(|m| !Arc::ptr_eq(m, mnt));
    // sc181: live unmount — drop the index entry before the back-ref
    // clear below (the chain is recomputed from `mp`).
    mount_index_remove(&mut state, mnt, &mp);
    // Expose the mount this one was STACKED ON (Linux umount semantics):
    // when a short-lived namespace mounted over an existing mountpoint
    // (systemd 255's credentials child overmounts /dev/shm as its
    // private workspace), the attach replaced the dentry slot; tearing
    // the namespace down must restore the UNDERLYING mount, not strand
    // the mountpoint slot empty — ub2404: every later credentials child
    // found no mount, mounted its own tmpfs, and when IT died the
    // slot stayed None with a bare mountpoint dentry left behind.
    let restore = newest_mount_at(&state.mounts, &mp);
    if let Some(under) = restore {
        drop(state);
        *mp.vfsmount.lock() = Some(under);
        mp.set_mount_flag(true);
    } else {
        drop(state);
        // No underlying mount. A mountpoint dentry the mount itself
        // created (inode-less — the walk's bare-dentry arm) would read
        // as a NEGATIVE dcache entry after this unmount and every
        // lookup of the name would fail ENOENT (same discipline as
        // vfs_umount's cleanup; drop it so the next walk re-resolves
        // the name against the underlying filesystem).
        if mp.get_inode().is_none() {
            let name = mp.get_name();
            let parent = mp.parent.lock().clone();
            if let Some(p) = parent {
                p.remove_child(&name);
            }
        }
    }
    mnt.root.clear_mountpoint_back();
    inotify_instance_detached(mnt);
}

/// Relative component names from `anc` down to `d` (exclusive of `anc`),
/// walking the dentry tree upward and hopping mount boundaries via the
/// fs-root mountpoint back-references. None when `d` is not a strict
/// descendant of `anc` (or is `anc` itself).
fn dentry_relpath_below(anc: &Arc<Dentry>, d: &Arc<Dentry>) -> Option<Vec<String>> {
    let mut cur = d.clone();
    let mut comps: Vec<String> = Vec::new();
    loop {
        if Arc::ptr_eq(&cur, anc) {
            // comps were collected child-first on the way up; the caller
            // wants them ancestor-first (a path relative to `anc`).
            comps.reverse();
            return Some(comps);
        }
        let next = {
            let parent = cur.parent.lock().clone();
            match parent {
                Some(p) => {
                    comps.push(cur.get_name());
                    p
                }
                None => {
                    // Top of a mounted filesystem: hop to its mountpoint in
                    // the covering tree so mounts under nested mounts are
                    // still recognized as descendants.
                    match cur.get_mountpoint_back() {
                        Some(m) => m,
                        None => return None,
                    }
                }
            }
        };
        cur = next;
    }
}

// ============================================================================
// sc181: mount-registry chain index (MS_REC bind clone scan)
// ============================================================================

/// sc181: pure-parent chain of a mountpoint dentry: [mp itself, each
/// parent, ..., the first parentless (fs-root) dentry]. Never crosses
/// mount hops — a chain lives inside ONE filesystem; cross-mount nesting
/// is resolved at query time by the DFS in `collect_subtree_mounts`
/// (mounts inside another mount's tree key their chains under that
/// mount's ROOT dentry, and the DFS descends into every found mount's
/// root). Dentry parents are immutable after creation, so the chain is
/// stable — the one exception (MS_MOVE-onto-"/" rehoming) rebuilds the
/// whole index.
fn mountpoint_chain(mp: &Arc<Dentry>) -> Vec<Arc<Dentry>> {
    let mut chain = Vec::new();
    let mut cur = mp.clone();
    loop {
        chain.push(cur.clone());
        let parent = cur.parent.lock().clone();
        match parent {
            Some(p) => cur = p,
            None => return chain,
        }
    }
}

/// Index one freshly attached mount under every dentry of its
/// mountpoint's parent chain. Callers hold VFS_STATE.
fn mount_index_insert(state: &mut VfsState, mnt: &Arc<VfsMountInternal>, mp: &Arc<Dentry>) {
    for d in mountpoint_chain(mp) {
        state
            .mount_chain_index
            .entry(Arc::as_ptr(&d) as usize)
            .or_insert_with(|| MountBucket {
                anchor: d.clone(),
                mounts: Vec::new(),
            })
            .mounts
            .push(mnt.clone());
    }
}

/// Drop one mount from the index. Callers hold VFS_STATE; `mp` must still
/// be the mount's live mountpoint (call before clear_mountpoint_back —
/// the chain is recomputed from it, and parents are immutable so it
/// matches the insertion-time chain).
fn mount_index_remove(state: &mut VfsState, mnt: &Arc<VfsMountInternal>, mp: &Arc<Dentry>) {
    for d in mountpoint_chain(mp) {
        let key = Arc::as_ptr(&d) as usize;
        let mut drop_key = false;
        if let Some(bucket) = state.mount_chain_index.get_mut(&key) {
            bucket.mounts.retain(|m| !Arc::ptr_eq(m, mnt));
            drop_key = bucket.mounts.is_empty();
        }
        if drop_key {
            state.mount_chain_index.remove(&key);
        }
    }
}

/// Rebuild the chain index from the registry (MS_MOVE-onto-"/" rehomed
/// mountpoint dentries to new parents; every cached chain changed).
fn mount_index_rebuild(state: &mut VfsState) {
    state.mount_chain_index.clear();
    let mounts = state.mounts.clone();
    for mnt in mounts.iter() {
        if let Some(mp) = mnt.root.get_mountpoint_back() {
            mount_index_insert(state, mnt, &mp);
        }
    }
}

/// sc181: the MS_REC clone set — mounts nested under `anc` — via the
/// chain index, replacing the old whole-registry scan
/// (`state.mounts.iter()` + `dentry_relpath_below` per mount, i.e.
/// O(registry x depth) parent climbs per bind; sc180 measured sandbox
/// mount phases at 1.7-1.9 s because of it).
///
/// Equivalence with the old scan, where the old predicate was
/// "dentry_relpath_below(anc, m.mp) is Some(non-empty)" (a parent climb
/// WITH mount hops from each registry mount's mountpoint):
/// - a mount whose PURE chain contains `anc` is in bucket[anc] — its
///   climb passes `anc`, relpath non-empty: cloned;
/// - a mount with mountpoint == `anc` (the governing mount itself, or a
///   stack) is in bucket[anc] too but has an EMPTY relpath: not cloned —
///   exactly the old `rel.is_empty()` filter — while its subtree still
///   is, so the DFS descends into its root dentry;
/// - a mount inside ANOTHER mount's filesystem tree never reaches `anc`
///   by pure parents (its chain tops at that mount's root); the DFS
///   finds it by descending into each found mount's root, whose bucket
///   contains every mount attached directly in its tree.
/// Results are sorted by attach sequence — byte-identical order to the
/// old registry scan — so stacked clones attach parents before children
/// (bind_clone_attach crosses earlier clones while walking).
fn collect_subtree_mounts(
    anc: &Arc<Dentry>,
    fresh_root: &Arc<Dentry>,
) -> Vec<(Vec<String>, Arc<Dentry>, MntFlags)> {
    let state = VFS_STATE.lock();
    let mut found: Vec<(u64, Vec<String>, Arc<Dentry>, MntFlags)> = Vec::new();
    // Visited-mount dedup as a SET, not a Vec scan: the ub2404 boot
    // wedged with one CPU monopolizing collect_subtree_mounts while
    // every other task piled up on VFS_STATE — the Vec::contains linear
    // probe made the DFS O(mounts^2) and a service-restart-polluted
    // registry (thousands of namespace rows) turned that into a
    // minutes-long critical section (MONOPOLIST-TICK pid=603 at
    // collect_subtree_mounts+0x239, the cmp/lea/jn scan loop; soft
    // lockups on CPUs 2/4/6/7; serial silent from there).
    let mut visited: BTreeSet<*const VfsMountInternal> = BTreeSet::new();
    let mut stack: Vec<Arc<Dentry>> = Vec::new();
    stack.push(anc.clone());
    while let Some(node) = stack.pop() {
        let Some(bucket) = state.mount_chain_index.get(&(Arc::as_ptr(&node) as usize)) else {
            continue;
        };
        for mnt in bucket.mounts.iter() {
            let mptr = Arc::as_ptr(mnt) as *const VfsMountInternal;
            if !visited.insert(mptr) {
                continue;
            }
            // Only the caller's own view: copy_tree() walks mnt_mounts,
            // the parent→child links inside ONE namespace's tree, so a
            // mount of another namespace is never reached from there.
            // With the single dentry tree every namespace's mount sits in
            // the same buckets (each systemd-executor's private
            // `rbind / /run/systemd/mount-rootfs` used to re-clone every
            // sibling executor's clones: 28 namespaces took the registry
            // from ~11k to 106k mounts and exhausted the kernel heap).
            // Out of view: not cloned, and not descended into either.
            if !crate::process::ns::mount_in_current_view(mnt.owner_ns, mnt.seq) {
                continue;
            }
            // Never clone the just-attached bind onto itself.
            if Arc::ptr_eq(&mnt.root, fresh_root) {
                continue;
            }
            let Some(mp) = mnt.root.get_mountpoint_back() else {
                continue;
            };
            // Mounts deeper inside this mount's tree key their chains
            // under its root dentry — descend regardless of whether this
            // mount itself gets cloned.
            stack.push(mnt.root.clone());
            if Arc::ptr_eq(&mp, anc) {
                // Mounted AT anc: empty relpath — the old rel.is_empty()
                // filter; not cloned itself.
                continue;
            }
            if let Some(rel) = dentry_relpath_below(anc, &mp) {
                if !rel.is_empty() {
                    found.push((mnt.seq, rel, mnt.root.clone(), *mnt.flags.lock()));
                }
            }
        }
        // Anomaly report (one line per call that crosses the threshold):
        // a subtree clone that visits thousands of mounts means the
        // registry is polluted (dying-namespace rows surviving) or the
        // walk escaped the source subtree — either way the MS_REC bind
        // cost is about to be visible in every VFS_STATE waiter.
        if visited.len() == 4096 {
            crate::pr_warn!(
                "vfs: MS_REC clone walk crossed {} mounts (registry pollution or subtree escape); registry mounts={} chain_index={}",
                visited.len(),
                state.mounts.len(),
                state.mount_chain_index.len()
            );
            // Identity sample: the 8 most-recently-attached registry rows'
            // mountpoint paths — who is filling the registry.
            let n = state.mounts.len();
            for m in state.mounts.iter().skip(n.saturating_sub(8)) {
                let mp = m
                    .root
                    .get_mountpoint_back()
                    .and_then(|d| d.build_path_rooted(None))
                    .unwrap_or_else(|| alloc::string::String::from("(no-mp)"));
                crate::pr_warn!("vfs: registry row mp={} seq={}", mp, m.seq);
            }
        }
    }
    drop(state);
    found.sort_by_key(|(seq, _, _, _)| *seq);
    found
        .into_iter()
        .map(|(_, rel, root, flags)| (rel, root, flags))
        .collect()
}

/// Bind mount: attach the subtree rooted at `source` over `target`
/// (Linux mount(2) with MS_BIND — do_loopback). OH's appspawn sandbox
/// construction binds /proc, /dev, /sys, /system/... into
/// /mnt/sandbox/<user>/<pkg>/, and init's system sandbox binds chipsets
/// the same way. The mount created at `target` SHARES the source
/// directory's inode: the target exposes the same tree through the same
/// inode ops (no copy, writes are visible on both sides, like Linux).
/// Target existence is the caller's (sys_mount's) path_lookup check;
/// source resolution follows symlinks and mounts on the way (/system is
/// a symlink into the /usr ext4 mount — the bind must capture the
/// resolved inode, exactly what path_lookup yields).
///
/// `recursive` (MS_BIND|MS_REC — every OH sandbox bind carries it):
/// clone the mounts nested under the source subtree at the
/// corresponding target paths (Linux clone_mnt of the whole subtree).
/// Without this the bind exposed only the source's own inode tree:
/// the /sys bind hid selinuxfs at /sys/fs/selinux, samgr's selinux
/// check failed closed, and every AddSystemAbility was denied —
/// hdf_devmgr (critical) crash-looped into a panic reboot (sc22).
pub fn vfs_bind_mount(
    source: &str,
    target: &str,
    mnt_flags: MntFlags,
    recursive: bool,
) -> Result<(), i32> {
    // sc98 mount-latency probe: phase breakdown of every bind (rate
    // limited). TSC cycles — relative attribution only; the appspawn
    // slog already showed per-mount wall time at 5-25 ms and growing
    // over the boot, and the growth curve tracks the registry size
    // printed here.
    #[cfg(feature = "x86_64")]
    let t0 = crate::arch::x86_64::cpu::read_counter();
    let src = match path_lookup(source, 0) {
        Ok(p) => p,
        Err(e) => {
            return Err(e);
        }
    };
    let inode = match src.inode.clone() {
        Some(i) => i,
        None => match src.dentry.as_ref().and_then(|d| d.get_inode()) {
            Some(i) => i,
            None => return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32()),
        },
    };
    // A bind clone inherits the source mount's read-only flag (Linux
    // clone_mnt copies mnt_flags minus propagation bits — a bind of a ro
    // mount IS ro; sc21). Without this, a mkdir/create under a bind of the
    // ro /usr or /vendor ext4 slipped past check_not_readonly (the new
    // mount carried only the syscall's flags), dove into the ext4 write
    // machinery, and surfaced as EIO — sc20's sandbox prep saw
    // mkdir '/mnt/sandbox/system/vendor/firmware' fail -5 where Linux
    // answers EROFS and init merely warns and moves on.
    let mnt_flags = if path_on_readonly_mount(source) {
        MntFlags::new(mnt_flags.bits() | MntFlags::MNT_READONLY)
    } else {
        mnt_flags
    };
    let fresh_root = vfs_mount(target, inode.clone(), mnt_flags);
    #[cfg(feature = "x86_64")]
    let t2 = crate::arch::x86_64::cpu::read_counter();

    // MS_REC: clone the mounts nested under the source subtree to the
    // same relative paths under the target (see the doc comment). The
    // enumeration hops ONE mount boundary outward from the resolved
    // source dentry: for a plain bind (/dev) that is equivalent, but for
    // OH's SELF-bind (/mnt/sandbox/<user>/<pkg> onto itself, re-flagging
    // propagation for pivot_root) the resolved dentry is the freshly
    // attached bind root whose subtree is still EMPTY — the appspawn
    // child mounts live under the ORIGINAL mountpoint dentry. Without
    // the hop (and without cloning at all for self-binds) the fresh
    // root shadowed the child binds: post-pivot /dev/null resolved to
    // the bare tmpfs dir and the child died at appspawn_common.c:350
    // "open dev_null error: 2" (sc27).
    //
    // sc31 LESSON — clones attach by fs-walking INSIDE the fresh bind
    // root, never by global-path vfs_mount() walks: the old global walk
    // fabricated INODE-LESS placeholder dentries for missing
    // intermediates (and stacked a clone of the just-made bind onto
    // itself). The placeholders then answered real lookups: every
    // '/mnt/...' resolution from inside the pivoted system sandbox hit
    // the stub 'sandbox' inside the /-bind copy and failed ENOENT —
    // appspawn's mkdir('/mnt/sandbox/100') returned -2 200k times and
    // no app binary ever exec'd (sc28). Linux clone_mnt builds the new
    // subtree by cloning dentries, so no placeholder can leak; here the
    // equivalent discipline is: walk the fresh root with plain fs
    // lookups (the bind root SHARES the source inode, so every mounted
    // subpath resolves), cross into earlier clones for stacking, and
    // DROP any clone whose path does not resolve — no fabrication.
    if recursive {
        let fresh_root = match fresh_root {
            Some(r) => r,
            None => return Ok(()),
        };
        // SELF-BINDS (source == target, OH's sandbox re-flag idiom):
        // skip the clone phase. Since vfs_mount attaches at the
        // CALLER-visible mountpoint (a9595213), every LATER bind's
        // target walk crosses this self-bind and lands INSIDE the copy
        // naturally — cloning the subtree again only stacks duplicate
        // mounts, ~50 per appspawn spawn, each registered forever (the
        // registry is never pruned), which made every later clone
        // enumeration slower until spawns blew appspawn's 3s watchdog
        // (sc37/sc38: 'wait child timeout', no app exec). The sc27
        // reason for cloning self-binds (post-pivot /dev/null shadowed
        // by a bare copy) is superseded by that attach-side fix.
        {
            let src_norm = source.trim_end_matches('/');
            let tgt_norm = target.trim_end_matches('/');
            if src_norm == tgt_norm {
                return Ok(());
            }
        }
        let anc = match src.dentry.clone() {
            Some(d) => d.get_mountpoint_back().unwrap_or(d),
            None => return Ok(()),
        };
        // sc181: indexed DFS over the mounts nested under the source
        // subtree (was: the whole-registry scan with a parent climb per
        // mount — O(registry x depth) per bind, the 1.7-1.9 s sandbox
        // mount phases in sc180's telemetry).
        let clones = collect_subtree_mounts(&anc, &fresh_root);
        #[cfg(feature = "x86_64")]
        let (t3, n_mounts) = {
            (
                crate::arch::x86_64::cpu::read_counter(),
                VFS_STATE.lock().mounts.len(),
            )
        };
        let nclones = clones.len();
        for (rel, root, flags) in clones {
            // Rate-limited (sc37 lesson): one boot printed 1,012,926 of
            // these — ~50 clones per spawn x the appspawn retry storm —
            // and the synchronous UART writes alone pushed every spawn
            // past appspawn's 3s child watchdog (exit -9 mid-prep,
            // forever). The clone list is visible in the first 200.
            bind_clone_attach(&fresh_root, &anc, &rel, &root, flags);
        }
        #[cfg(feature = "x86_64")]
        {
            let t4 = crate::arch::x86_64::cpu::read_counter();
#[cfg(any(feature = "aarch64", feature = "riscv64"))]
            static MTPROBE_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
        }
    }
    Ok(())
}

/// Attach one MS_REC clone `src_root` at `rel` INSIDE the fresh bind root.
///
/// Walks the fresh root's dentry tree with dcache hits and fs lookups
/// only — crossing mounts already cloned there so stacked submounts land
/// where lookups traverse them — and silently drops the clone when a
/// component does not resolve: the bind root SHARES the source inode, so
/// every genuinely mounted subpath resolves; a miss means we would be
/// fabricating a placeholder dentry, which is exactly the sc31 bug (stubs
/// answered real lookups with ENOENT forever).
fn bind_clone_attach(
    fresh_root: &Arc<Dentry>,
    src_base: &Arc<Dentry>,
    rel: &[String],
    src_root: &Arc<Dentry>,
    flags: MntFlags,
) {
    let mut cur = fresh_root.clone();
    // Parallel SOURCE-side cursor (mount-crossing, like the target walk):
    // the fallback inode source for kernel-created mountpoints — see the
    // miss arm below (ub2404-login flip6).
    let mut src_cur = src_base.clone();
    let Some(last) = rel.last() else { return };
    for comp in rel.iter() {
        // Cross an earlier clone attached at this level: later siblings
        // must land inside the stacked copy, matching lookup traversal.
        cur = follow_mount(cur);
        let is_last = core::ptr::eq(comp, last);
        if is_last {
            let child = match cur.lookup_child(comp) {
                Some(c) => c,
                None => {
                    let dir_inode = match cur.get_inode() {
                        Some(i) => i,
                        None => return, // placeholder territory — drop the clone
                    };
                    let ops = match dir_inode.ops.as_ref() {
                        Some(o) => o,
                        None => return,
                    };
                    let child_inode = match {
                        // INV-VFSOPS-1 dispatchers (best-effort clone
                        // attach: every miss maps to None — try source side).
                        let ino = match ops.call_lookup(
                            &*dir_inode,
                            comp.as_bytes(),
                            Err(errno::Errno::NoSuchFileOrDirectory),
                        ) {
                            // absent on disk — try source side
                            Err(_) => None,
                            Ok(ino) => Some(ino),
                        };
                        match ino {
                            Some(ino) => match ops.call_iget(
                                &*dir_inode,
                                comp.as_bytes(),
                                ino,
                                Err(errno::Errno::NoSuchFileOrDirectory),
                            ) {
                                Ok(i) => Some(i),
                                Err(_) => None,
                            },
                            None => None,
                        }
                    } {
                        Some(i) => i,
                        // SOURCE-SIDE FALLBACK (ub2404-login flip6, 2026-11-15):
                        // the mountpoint has no on-disk entry — /proc, /dev,
                        // /sys on a rootfs image without baked placeholder
                        // dirs. The ORIGINAL tree still has the dentry (the
                        // mount created it in the dcache), so the clone's
                        // target child can carry THAT dentry's inode. This
                        // is not fabrication: the source-side dentry exists
                        // and is the very thing being bound. Without this,
                        // the recursive bind of "/" dropped the /proc,
                        // /dev, /sys clones — walks through the bind copy
                        // (and, combined with the root flip, the whole
                        // post-flip view) lost every kernel-created
                        // mountpoint and namespace-sandboxed execs died
                        // 203/EXEC (flip6 [thru]/[post] matrices).
                        //
                        // The mountpoint dentry itself carries NO inode
                        // (vfs_mount's creation arm only attaches the mount
                        // — the inode lives on the mount's root dentry), so
                        // take the inode the WALK would reach: cross the
                        // mount and read its root's inode (flip6 round 2:
                        // every clone was dropped here because /proc, /sys,
                        // /dev, /run mountpoints are all inode-less
                        // kernel-created dentries — FLIP6-ATTACH kids 0->0
                        // x9, [thru] matrix all ERR).
                        None => match src_cur.lookup_child(comp) {
                            Some(sd) => match sd
                                .get_inode()
                                .or_else(|| follow_mount(sd.clone()).get_inode())
                            {
                                Some(i) => i,
                                None => return,
                            },
                            None => return, // genuinely absent — drop the clone
                        },
                    };
                    let d = Arc::new(Dentry::new(comp.clone()));
                    d.set_inode(child_inode);
                    d.set_parent(cur.clone());
                    cur.add_child(comp.clone(), d.clone());
                    d
                }
            };
            let Some(root_inode) = src_root.get_inode() else { return };
            let mounted_root = Arc::new(Dentry::new(String::from("/")));
            mounted_root.set_inode(root_inode);
            mounted_root.set_hashed();
            let mnt_desc = Arc::new(VfsMountInternal::new(mounted_root.clone(), flags));
            child.set_mount(mnt_desc.clone());
            mounted_root.set_mountpoint_back(child.clone());
            mnt_desc.set_mountpoint(&child);
            let mut state = VFS_STATE.lock();
            state.mounts.push(mnt_desc.clone());
            // sc181: index the clone under its mountpoint chain too.
            mount_index_insert(&mut state, &mnt_desc, &child);
            drop(state);
            // sc98: MS_REC clones belong to the caller's namespace too —
            // a dying private ns must unmount them with the rest.
            crate::process::ns::ns_track_vfsmount(mnt_desc);
            return;
        }
        // Intermediate component — dcache hit or fs lookup; never fabricate
        // (the source-side fallback below only carries inodes of dentries
        // that exist in the ORIGINAL tree).
        cur = match cur.lookup_child(comp) {
            Some(c) => c,
            None => {
                let dir_inode = match cur.get_inode() {
                    Some(i) => i,
                    None => return,
                };
                let ops = match dir_inode.ops.as_ref() {
                    Some(o) => o,
                    None => return,
                };
                let child_inode = match {
                    // INV-VFSOPS-1 dispatchers (best-effort clone
                    // attach: every miss maps to None — try source side).
                    let ino = match ops.call_lookup(
                        &*dir_inode,
                        comp.as_bytes(),
                        Err(errno::Errno::NoSuchFileOrDirectory),
                    ) {
                        // absent on disk — try source side
                        Err(_) => None,
                        Ok(ino) => Some(ino),
                    };
                    match ino {
                        Some(ino) => match ops.call_iget(
                            &*dir_inode,
                            comp.as_bytes(),
                            ino,
                            Err(errno::Errno::NoSuchFileOrDirectory),
                        ) {
                            Ok(i) => Some(i),
                            Err(_) => None,
                        },
                        None => None,
                    }
                } {
                    Some(i) => i,
                    // SOURCE-SIDE FALLBACK — see the final arm's comment
                    // (including the inode-less mountpoint crossing).
                    None => match src_cur.lookup_child(comp) {
                        Some(sd) => match sd
                            .get_inode()
                            .or_else(|| follow_mount(sd.clone()).get_inode())
                        {
                            Some(i) => i,
                            None => return,
                        },
                        None => return,
                    },
                };
                let d = Arc::new(Dentry::new(comp.clone()));
                d.set_inode(child_inode);
                d.set_parent(cur.clone());
                cur.add_child(comp.clone(), d.clone());
                d
            }
        };
        // Advance the parallel source cursor (mount-crossing, like the
        // target walk): deeper kernel-created mountpoints (/proc/sys/...)
        // resolve through it when the disk has no placeholder entries.
        src_cur = match src_cur.lookup_child(comp) {
            Some(c) => follow_mount(c),
            None => src_cur,
        };
    }
}

/// Move a mount: mount(2) with MS_MOVE re-attaches the filesystem
/// mounted at `from` over `to` (Linux move_mount/MS_MOVE — OH's
/// switch_root moves /dev,/proc,/sys,/run into the new root's tree and
/// finally moves /usr onto /, replacing the initramfs root).
///
/// `to == "/"` overlays the VFS root the same way `vfs_mount("/")`
/// does (root inode replacement), and additionally drops the old
/// root's cached children so ramdisk names cannot shadow the moved-in
/// filesystem's root (lookups resolve through the new root inode).
/// Virtual switch_root for a PRIVATE mount namespace — the shadowing-
/// correct answer for `MS_MOVE <crafted-root> /` from a namespace child.
///
/// systemd 255's mount_namespace() builds a recursive clone of / under
/// /run/systemd/mount-rootfs, applies the service's mount entries onto
/// the CLONE, then does `mount(root, "/", MS_MOVE)` + chroot inside the
/// service's own CLONE_NEWNS (namespace.c: root = "/run/systemd/
/// mount-rootfs"; the temporary dir "prevents any mounts from being
/// potentially obscured by other mounts we already applied"). In the
/// reference the MS_MOVE re-roots ONLY that namespace.
///
/// Rux has one dentry tree: the old code swapped the GLOBAL root (root
/// inode swap + child rehome) and every OTHER task — PID 1 included —
/// inherited the service's crafted root; when the namespace then died,
/// its Drop unmounted the tracked mounts, tearing pieces off the LIVE
/// root (serial-155614: journald's teardown left /dev/shm ENOENT,
/// /proc/<pid>/mountinfo ENOENT, udevd 226/NAMESPACE, random-seed and
/// sysusers failing downstream). The reference behavior — caller gets
/// the new root, everyone else keeps theirs — is produced WITHOUT a
/// namespace-private mount tree by re-rooting only the CALLER:
///
///  - the crafted tree stays attached at its global path (its mounts
///    keep their registry rows and the namespace keeps its teardown
///    list — Drop still detaches exactly what this ns attached);
///  - the task's fs root becomes (root-path = the crafted mountpoint's
///    global path, root-dentry = the crafted mount's root), so every
///    absolute lookup starts INSIDE the crafted tree (path_lookup's
///    fast-base) and every mount/remount from this task resolves
///    through the root-path prefix INTO the crafted tree (the same
///    discipline vfs_attach_mount_at / vfs_mount already apply for
///    chrooted tasks — flag flips stay private to the clone);
///  - getcwd answers root-relative paths (build_path_rooted), so the
///    service sees "/" like after a real pivot.
///
/// Consumed by sys_mount's MS_MOVE and sys_move_mount when the target is
/// "/" and the caller's mount namespace is not the init namespace.
pub fn vfs_virtual_switch_root(from: &str) -> Result<(), i32> {
    if from == "/" {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    // Source: the MOUNTPOINT dentry (final component not followed) —
    // the same walk discipline as vfs_move_mount's from-side.
    let src_child = {
        let vfs_root = VFS_STATE.lock().root_dentry.clone()
            .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
        let comps: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
        let mut current = vfs_root;
        for (i, component) in comps.iter().enumerate() {
            let child = match current.lookup_child(component) {
                Some(c) => c,
                None => {
                    crate::pr_warn!(
                        "vswitch-root: walk miss at '{}' of '{}' (pid {})",
                        component,
                        from,
                        crate::process::current_pid()
                    );
                    return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
                }
            };
            current = if i + 1 == comps.len() {
                child
            } else {
                follow_mount(child)
            };
        }
        current
    };
    let mnt = match src_child.get_mount() {
        Some(m) => m.clone(),
        None => {
            crate::pr_warn!(
                "vswitch-root: no mount object at '{}' (pid {})",
                from,
                crate::process::current_pid()
            );
            return Err(errno::Errno::InvalidArgument.as_neg_i32());
        }
    };
    // The crafted root must be ATTACHED (a mountpoint back-ref exists);
    // a detached mount fd or a plain directory is EINVAL, like Linux
    // refusing to MS_MOVE a non-mount.
    if mnt.root.get_mountpoint_back().is_none() {
        crate::pr_warn!(
            "vswitch-root: no attached mount at '{}' (pid {})",
            from,
            crate::process::current_pid()
        );
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }

    // Re-root the CALLER (path + dentry, chroot discipline).
    if let Some(task) = crate::sched::current() {
        if let Some(fs) = task.fs_arc() {
            fs.set_root_with_dentry(from.as_bytes(), Some(mnt.root.clone()));
        }
    }

    // Namespace anchor: setns(CLONE_NEWNS) re-anchoring and Drop
    // bookkeeping read ns.root; record the crafted root like a pivot.
    let ns = crate::process::ns::current_mnt_ns();
    *ns.root.lock() = Some(mnt.root.clone());
    // Teardown tracking (mntput-on-nsput): the attach path usually
    // tracked this mount already — dedupe by identity so Drop unmounts
    // it exactly once.
    {
        let mut list = ns.vfs_mounts.lock();
        if !list.iter().any(|m| alloc::sync::Arc::ptr_eq(m, &mnt)) {
            list.push(mnt.clone());
        }
    }
    crate::pr_info!(
        "vswitch-root: task re-rooted at '{}' (pid {})",
        from,
        crate::process::current_pid()
    );
    Ok(())
}

pub fn vfs_move_mount(from: &str, to: &str) -> Result<(), i32> {
    if from == "/" {
        return Err(errno::Errno::DeviceOrResourceBusy.as_neg_i32());
    }

    // Source: the MOUNTPOINT dentry (not the mounted root) — the walk
    // follows mounts on the way but takes the final component without
    // following, so `from` names the covered dentry that carries the
    // VfsMountInternal. Intermediate results must cross their mounts
    // (path_lookup discipline): resolving /mnt/data descends into the
    // tmpfs mounted on /mnt BEFORE looking up "data" — the old walk
    // looked "data" up in the ramdisk's /mnt placeholder and OH's
    // switch_root MS_MOVE /mnt/data → /usr/mnt/data failed ENOENT
    // (lb9: switch_root.c:121), stranding that tmpfs.
    let src_child = {
        let vfs_root = VFS_STATE.lock().root_dentry.clone()
            .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
        let comps: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
        let mut current = vfs_root;
        for (i, component) in comps.iter().enumerate() {
            let child = current
                .lookup_child(component)
                .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
            current = if i + 1 < comps.len() {
                follow_mount(child)
            } else {
                child
            };
        }
        current
    };
    let mnt = src_child
        .get_mount()
        .ok_or(errno::Errno::InvalidArgument.as_neg_i32())?
        .clone();

    // Detach from the source mountpoint.
    // sc181: drop the chain-index entry first (the chain is recomputed
    // from the still-live mountpoint back-ref).
    {
        let mut state = VFS_STATE.lock();
        mount_index_remove(&mut state, &mnt, &src_child);
    }
    src_child.clear_mount();
    mnt.root.clear_mountpoint_back();

    if to == "/" {
        // Root overlay: root inode := moved mount's root inode; the moved
        // mount's cached children (the /proc, /dev, ... mounts the
        // switcher attached under it) are rehomed onto the VFS root so
        // they stay reachable; then the OLD root's stale ramdisk children
        // are gone with the swap (fresh names resolve through the new
        // root inode's directory ops). Mirrors vfs_mount("/")'s inode
        // overlay plus the MS_MOVE child carry-over.
        let mut state = VFS_STATE.lock();
        state.mounts.retain(|m| !Arc::ptr_eq(m, &mnt));
        if let Some(root) = state.root_dentry.clone() {
            // SELF-BIND FLIP (ub2404-login, 2026-11-15): when the moved
            // mount's root carries the SAME inode as the VFS root, the
            // mount is a recursive bind OF "/" itself (systemd v255's
            // executor idiom: mount("/", "/run/systemd/mount-rootfs",
            // MS_BIND|MS_REC) ... mount(".", "/", MS_MOVE)). The
            // wipe-and-rehome below annihilates in that shape —
            // clear_children() empties the root's map and
            // rehome_children_into moves the (same, now-empty) alias
            // children — orphaning every top-level dentry INCLUDING the
            // kernel-created mountpoints (/proc, /dev, /sys: dcache-only,
            // no on-disk entry to re-resolve). Post-flip lookups then hit
            // the bare ext4 placeholders and every namespace-sandboxed
            // service died 203/EXEC on execve("/proc/self/fd/N") while
            // open() still worked through the procfs string shortcut
            // (flip6 probe, ser-154804). Linux's view after this move is
            // IDENTICAL to before (the moved tree IS the root tree): drop
            // the mount and keep the tree untouched.
            let self_bind = match (mnt.root.get_inode(), root.get_inode()) {
                (Some(a), Some(b)) => Arc::ptr_eq(&a, &b),
                _ => false,
            };
            if self_bind {
                crate::pr_info!(
                    "move_mount: self-bind flip onto / — identity, tree kept"
                );
                return Ok(());
            }
            if let Some(inode) = mnt.root.get_inode() {
                root.set_inode(inode);
            }
            root.clear_children();
            mnt.root.rehome_children_into(&root);
            // sc181: rehoming reparented every mountpoint dentry under
            // the moved root — all cached chains changed wholesale.
            mount_index_rebuild(&mut state);
        }
        return Ok(());
    }

    // Regular target: find-or-create the mountpoint dentry (same walk
    // discipline as vfs_mount — follow mounts on intermediate nodes).
    let comps: Vec<&str> = to.split('/').filter(|s| !s.is_empty()).collect();
    let vfs_root = VFS_STATE.lock().root_dentry.clone()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    let mut current = vfs_root;
    current = follow_mount(current);
    for (i, component) in comps.iter().enumerate() {
        let is_last = i + 1 == comps.len();
        let name = String::from(*component);
        let child = match current.lookup_child(&name) {
            Some(existing) => existing,
            None => {
                let d = Arc::new(Dentry::new(name.clone()));
                d.set_parent(current.clone());
                current.add_child(name.clone(), d.clone());
                d
            }
        };
        if is_last {
            child.set_mount(mnt.clone());
            // Re-point the moved mount's root at the new mountpoint (the
            // back-reference drives the mountpoint prefix in dentry paths;
            // see vfs_mount).
            mnt.root.set_mountpoint_back(child.clone());
            mnt.set_mountpoint(&child);
            // sc181: index at the NEW mountpoint's chain.
            let mut state = VFS_STATE.lock();
            mount_index_insert(&mut state, &mnt, &child);
        } else {
            current = follow_mount(child);
        }
    }
    Ok(())
}

/// Attach a DETACHED mount object (fsmount/open_tree-CLONE product, or a
/// mount just detached by move_mount) at `target` — the move_mount(2)
/// attach step. Shares the mountpoint-walk discipline of vfs_mount:
/// intermediate components cross their mounts, the final dentry is
/// found-or-created and receives the mount.
///
/// Returns the mountpoint dentry the mount landed on (for registry
/// bookkeeping by the caller).
pub fn vfs_attach_mount_at(
    mnt: &Arc<VfsMountInternal>,
    target: &str,
) -> Result<Arc<Dentry>, i32> {
    // Namespace discipline (same as vfs_mount): attach at the mountpoint
    // AS THE CALLER SEES IT.
    let owned_target;
    let target = {
        let root = get_process_root();
        if root != "/" && target.starts_with('/') {
            owned_target = format!("{}{}", root.trim_end_matches('/'), target);
            owned_target.as_str()
        } else {
            target
        }
    };

    let mut state = VFS_STATE.lock();
    let vfs_root = state
        .root_dentry
        .clone()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    if target == "/" {
        // Root attach: overlay the VFS root's inode with the mount's root
        // inode and carry the mount's cached children over (same policy
        // as vfs_move_mount's to == "/" arm).
        state.mounts.retain(|m| !Arc::ptr_eq(m, mnt));
        if let Some(inode) = mnt.root.get_inode() {
            vfs_root.set_inode(inode);
        }
        vfs_root.clear_children();
        mnt.root.rehome_children_into(&vfs_root);
        mount_index_rebuild(&mut state);
        return Ok(vfs_root);
    }

    let comps: Vec<&str> = target.split('/').filter(|s| !s.is_empty()).collect();
    let mut current = vfs_root;
    current = follow_mount(current);
    let mut mountpoint: Option<Arc<Dentry>> = None;
    for (i, component) in comps.iter().enumerate() {
        let is_last = i + 1 == comps.len();
        let name = String::from(*component);
        let child = match current.lookup_child(&name) {
            Some(existing) => existing,
            None => {
                let d = Arc::new(Dentry::new(name.clone()));
                d.set_parent(current.clone());
                current.add_child(name.clone(), d.clone());
                d
            }
        };
        if is_last {
            child.set_mount(mnt.clone());
            mnt.root.set_mountpoint_back(child.clone());
            mnt.set_mountpoint(&child);
            state.mounts.push(mnt.clone());
            mount_index_insert(&mut state, mnt, &child);
            mountpoint = Some(child);
        } else {
            current = follow_mount(child);
        }
    }
    let mountpoint = mountpoint
        .ok_or(errno::Errno::InvalidArgument.as_neg_i32())?;
    // ns_track_vfsmount must run AFTER dropping VFS_STATE (lazy
    // ns init reaches get_vfs_root() — see the sc98 note in vfs_mount).
    drop(state);
    crate::process::ns::ns_track_vfsmount(mnt.clone());
    Ok(mountpoint)
}

/// The TOPMOST mount covering `path` — the mount whose flags
/// mount_setattr/reconfigure apply (Linux path mounting semantics: the
/// last-mounted mount at the terminal dentry, or the mount crossed on
/// the way down when none sits on the terminal dentry).
pub fn vfs_covering_mount(path: &str) -> Option<Arc<VfsMountInternal>> {
    let owned;
    let path = {
        let root = get_process_root();
        if root != "/" && path.starts_with('/') {
            owned = format!("{}{}", root.trim_end_matches('/'), path);
            owned.as_str()
        } else {
            path
        }
    };
    let vfs_root = VFS_STATE.lock().root_dentry.clone()?;
    // vfs_remount's walk discipline: check for a mount on the current
    // dentry BEFORE each component (the topmost mount covering the path
    // wins; a mount stacked AT the terminal dentry shadows everything
    // crossed on the way down).
    let mut current = vfs_root;
    let mut crossed: Option<Arc<VfsMountInternal>> = None;
    for component in path.split('/').filter(|s| !s.is_empty()) {
        if let Some(mnt) = current.get_mount() {
            crossed = Some(mnt.clone());
            current = mnt.root.clone();
        }
        current = current.lookup_child(component)?;
    }
    current.get_mount().or(crossed)
}

/// Detach a mount from its current mountpoint (move_mount's from-side
/// for an attached mount): drops the registry row and index entry and
/// clears the dentry/back-reference links. The mount object itself
/// (Arc) stays alive for re-attachment.
pub fn vfs_detach_mount(mnt: &Arc<VfsMountInternal>) -> Result<(), i32> {
    let mp = mnt
        .root
        .get_mountpoint_back()
        .ok_or(errno::Errno::InvalidArgument.as_neg_i32())?;
    {
        let mut state = VFS_STATE.lock();
        // sc181: drop the chain-index entry BEFORE the back-ref clear
        // (the chain is recomputed from the still-live mountpoint).
        mount_index_remove(&mut state, mnt, &mp);
        state.mounts.retain(|m| !Arc::ptr_eq(m, mnt));
    }
    // Only clear the slot when this mount is still the live one there (a
    // newer stacked mount owns the slot — same guard as vfs_umount_object).
    {
        let mut cur = mp.vfsmount.lock();
        if let Some(top) = cur.as_ref() {
            if Arc::ptr_eq(top, mnt) {
                *cur = None;
            }
        }
        mp.set_mount_flag(cur.is_some());
    }
    mnt.root.clear_mountpoint_back();
    Ok(())
}

/// The mount GOVERNING `d`: the topmost mount stacked ON the dentry, or
/// — when none sits on it — the mount whose filesystem tree contains it
/// (the climb walks parent links up to a mounted root, then outward
/// through its mountpoint). None means the dentry lives in the root
/// filesystem proper (no VfsMountInternal covers it — the global root
/// overlay). open_tree(CLONE) clones this object; "/" answers None and
/// callers fall back to cloning the root inode.
pub fn vfs_governing_mount_of(d: &Arc<Dentry>) -> Option<Arc<VfsMountInternal>> {
    if let Some(m) = d.get_mount() {
        return Some(m);
    }
    let mut cur = d.clone();
    loop {
        // SAFETY: plain parent-pointer read under its spinlock.
        let parent = cur.parent.lock().clone();
        match parent {
            Some(p) => cur = p,
            None => {
                // A filesystem root. Mounted? (mountpoint back-ref set.)
                if let Some(_mp) = cur.mountpoint_dentry() {
                    // Find the registry mount whose root IS this dentry —
                    // a newer stack on the same mountpoint may own the
                    // dentry's vfsmount slot, so the registry is the
                    // authority (rare path; a short scan).
                    let state = VFS_STATE.lock();
                    let found = state
                        .mounts
                        .iter()
                        .rev()
                        .find(|m| Arc::ptr_eq(&m.root, &cur))
                        .cloned();
                    if let Some(m) = found {
                        return Some(m);
                    }
                    // Mountpoint back-ref without a registry row (torn
                    // detach): treat as unmounted, climb outward.
                    cur = _mp;
                } else {
                    // The global root — the root filesystem, no mount.
                    return None;
                }
            }
        }
    }
}

/// fsctx (open_tree AT_RECURSIVE): materialize recorded submount clones
/// at their relative paths INSIDE a freshly attached mount root — the
/// same never-fabricate walk the MS_REC bind clone uses
/// (bind_clone_attach; see the sc31 lesson there). `src_base` is the
/// ORIGINAL subtree root the rel-paths are relative to (open_tree's
/// resolved source `anc`): the source-side fallback cursor's start, so
/// kernel-created mountpoints (/proc, /dev, /sys: dcache-only, no
/// on-disk entries) resolve through it. None falls back to the clone
/// root itself — only fsmount passes None, and it never carries
/// submounts.
pub fn vfs_clone_submounts(
    root: &Arc<Dentry>,
    src_base: Option<&Arc<Dentry>>,
    clones: &[(Vec<String>, Arc<Dentry>, MntFlags)],
) {
    let base = src_base.unwrap_or(root);
    for (rel, src_root, flags) in clones {
        bind_clone_attach(root, base, rel, src_root, *flags);
    }
}

/// fsctx (open_tree CLONE|AT_RECURSIVE): the mounts nested under `anc`,
/// as relative-path clone descriptors (see collect_subtree_mounts).
/// `fresh_root` is the clone's own root — used to skip self-cloning.
pub fn vfs_collect_submounts(
    anc: &Arc<Dentry>,
    fresh_root: &Arc<Dentry>,
) -> Vec<(Vec<String>, Arc<Dentry>, MntFlags)> {
    collect_subtree_mounts(anc, fresh_root)
}

/// The registry's (/proc/mounts) row for the mountpoint path `mp`, if
/// one exists — move_mount's row relocation needs the old device/type.
pub fn vfs_mount_registry_row(
    mp: &str,
) -> Option<(String, String)> {
    crate::fs::mount::get_mounts()
        .into_iter()
        .find(|(_, m, _, _)| m == mp)
        .map(|(dev, _, ty, _)| (dev, ty))
}

/// Filesystem type identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsType {    /// RootFS (memory-backed)
    RootFS,
    /// ext4 filesystem
    Ext4,
    /// procfs
    ProcFS,
    /// devfs
    DevFS,
    /// Unknown
    Unknown,
}

impl FsType {
    /// Parse filesystem type from a string (e.g., "ext4", "proc", "devfs").
    pub fn from_str(s: &str) -> Result<Self, i32> {
        match s {
            "ext4" => Ok(FsType::Ext4),
            "proc" | "procfs" => Ok(FsType::ProcFS),
            "devfs" | "devtmpfs" => Ok(FsType::DevFS),
            "rootfs" | "ramfs" => Ok(FsType::RootFS),
            _ => Err(errno::Errno::InvalidArgument.as_neg_i32()),
        }
    }
}

// ============================================================================
// VFS Initialization
// ============================================================================

/// Initialize VFS
pub fn init() {
    crate::pr_info!("vfs: Initializing Virtual File System...");

    {
        let mut state = VFS_STATE.lock();
        // Create VFS root dentry (inode will be set by first vfs_mount("/"))
        let root = Arc::new(Dentry::new(String::from("/")));
        root.set_hashed();
        state.root_dentry = Some(root.clone());
        vfs_root_publish(&root);
        state.initialized = true;
    }

    crate::pr_info!("vfs: VFS layer initialized [OK]");
}

// ============================================================================
// Path Lookup (Unified Path Resolution)
// ============================================================================

/// Resolve path to determine which filesystem it belongs to
///
/// Returns (filesystem_type, relative_path_within_filesystem)
///
/// The relative path preserves the leading "/" separator after the mount point.
/// For example:
/// Get current working directory
fn get_cwd() -> String {
    if let Some(current) = crate::sched::current() {
        // Verify alignment of the underlying pointer (fixes H62).
        let ptr = current as *const crate::process::task::Task;
        if (ptr as usize) % core::mem::align_of::<crate::process::task::Task>() != 0 {
            return String::from("/");
        }
        let cwd_bytes = current.get_cwd();
        match core::str::from_utf8(&cwd_bytes) {
            Ok(s) => String::from(s),
            Err(_) => String::from("/"),
        }
    } else {
        String::from("/")
    }
}

/// Convert relative path to absolute path
fn make_absolute(path: &str) -> String {
    if path.starts_with('/') {
        String::from(path)
    } else {
        let cwd = get_cwd();
        if cwd.ends_with('/') {
            format!("{}{}", cwd, path)
        } else {
            format!("{}/{}", cwd, path)
        }
    }
}

// ============================================================================
// chroot (P1): per-task root prefix in path resolution
// ============================================================================

/// The current task's root path ("/" when not chrooted). The root is stored
/// as a REAL (global-namespace) path in fs_struct; a chrooted task resolves
/// absolute paths by prefixing it. Kernel threads / early boot see "/".
pub fn get_process_root() -> String {
    if let Some(current) = crate::sched::current() {
        let root = current.get_root();
        match core::str::from_utf8(&root) {
            Ok(s) if !s.is_empty() => {
                // Normalize (the stored root was normalized at chroot time,
                // but be defensive against a stale FDT-shared value).
                let n = path_normalize(s);
                String::from(n)
            }
            _ => String::from("/"),
        }
    } else {
        String::from("/")
    }
}

/// Whether the current task runs under a chroot (root != "/").
pub fn chrooted() -> bool {
    get_process_root() != "/"
}

/// (perf-syscall lane) The allocation-free chroot probe for
/// path_lookup's fast path: reads the fs_struct slots directly instead
/// of materializing the root String (get_root() allocates a Vec and,
/// with a recorded root dentry, walks the whole parent chain — ~5 heap
/// objects per call, paid 3x per lookup before this).
pub fn process_rooted() -> bool {
    match crate::sched::current() {
        Some(t) => t.process_rooted_cheap(),
        None => false,
    }
}

/// (perf-syscall lane) Fast normality probe: true when `abs` (an
/// absolute path) is already in path_normalize's normal form — no
/// empty components, no "."/".." components, no trailing slash. One
/// byte scan, no allocations; lets the common clean-absolute-path
/// lookup skip path_normalize entirely.
fn path_is_normalized_fast(abs: &str) -> bool {
    if abs.is_empty() || !abs.starts_with('/') {
        return false;
    }
    if abs == "/" {
        return true;
    }
    if abs.ends_with('/') {
        return false;
    }
    // No empty component (== "//"), no "." or ".." component. Walk
    // slash-separated segments.
    let bytes = abs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // skip the separator
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i] != b'/' {
            i += 1;
        }
        let seg = &abs[start..i];
        if seg.is_empty() {
            return false; // "//"
        }
        if seg == "." || seg == ".." {
            return false;
        }
    }
    true
}

/// The current task's cwd AS THE USER SEES IT: relative to the task root
/// (the getcwd(3) string, e.g. "/bin" under chroot("/usr")). Callers that
/// feed the result into path_lookup-style resolution — which PREFIXES the
/// task root onto absolute paths — must join relative user paths against
/// THIS string, not the global cwd: joining the global cwd produced
/// absolute paths that the prefixer then double-prefixed (every relative
/// chdir()/openat(AT_FDCWD) under chroot() failed with ENOENT).
///
/// Falls back to the global cwd when the cwd is not representable under
/// the root (cwd outside the jail — string roots cannot express that; the
/// lookup then clamps at the jail root, which is the same place ".."
/// stops).
pub fn get_cwd_user() -> String {
    if let Some(current) = crate::sched::current() {
        // SAFETY: current is the running task's Task pointer from
        // sched::current(); fs_arc() only clones the Arc out of it.
        if let Some(fs) = current.fs_arc() {
            let root = get_process_root();
            if root == "/" {
                return get_cwd();
            }
            if let Some(cwd_d) = fs.cwd_dentry() {
                if let Some(root_d) = fs.root_dentry() {
                    if let Some(p) = cwd_d.build_path_rooted(Some(&root_d)) {
                        return p;
                    }
                }
                // cwd outside the jail: use the global cwd; the ".."
                // clamp keeps the lookup inside the jail.
                return cwd_d.build_path();
            }
            // Legacy string-only state: strip the root prefix.
            let cwd = get_cwd();
            let trimmed = root.trim_end_matches('/');
            if cwd == trimmed {
                return String::from("/");
            }
            if let Some(rel) = cwd.strip_prefix(&format!("{}/", trimmed)) {
                return format!("/{}", rel);
            }
            return cwd;
        }
    }
    get_cwd()
}

/// User-visible path of a dentry — Linux d_path() semantics: the string is
/// computed relative to the ROOT OF THE READING TASK, not the global root.
/// This is what /proc/<pid>/fd/N readlink and /proc/<pid>/maps show: a
/// chrooted reader sees jail-relative names ("/bin/init"), an unchrooted
/// reader sees the global path (same string, since the jail prefix is
/// absent). Falls back to the global path when the dentry is not under the
/// reader's root (display-only; Linux prints "(unreachable)" there).
pub fn dentry_user_path(dentry: &alloc::sync::Arc<crate::fs::dentry::Dentry>) -> String {
    if let Some(current) = crate::sched::current() {
        // SAFETY: current is the running task's Task pointer from
        // sched::current(); fs_arc() only clones the Arc out of it.
        if let Some(fs) = current.fs_arc() {
            if let Some(root_d) = fs.root_dentry() {
                return dentry
                    .build_path_rooted(Some(&root_d))
                    .unwrap_or_else(|| dentry.build_path());
            }
        }
    }
    dentry.build_path()
}

/// Interpret `path` in the current task's namespace: absolute paths get the
/// chroot prefix prepended; relative paths stay cwd-joined (cwd is stored
/// as a real path, so the result is always a real-namespace path).
fn make_absolute_rooted(path: &str) -> String {
    if !path.starts_with('/') {
        return make_absolute(path);
    }
    let root = get_process_root();
    if root == "/" {
        return String::from(path);
    }
    let trimmed = root.trim_end_matches('/');
    debug_assert!(!trimmed.is_empty());
    format!("{}{}", trimmed, path)
}

/// Is `abs` (an unnormalized real-namespace path) at or under `root`?
fn is_under_root(abs: &str, root: &str) -> bool {
    if root == "/" {
        return true;
    }
    let trimmed = root.trim_end_matches('/');
    abs == trimmed || abs.starts_with(&format!("{}/", trimmed))
}

/// Lexical normalization with a chroot floor: ".." never pops above
/// `root`'s component depth (Linux follow_dotdot stops at nd->root). When
/// the path is not under the root (cwd outside the jail — allowed after
/// chroot in Linux too, the classic fchdir escape) the floor is the real
/// root, i.e. plain path_normalize semantics.
fn normalize_with_root(abs: &str, root: &str) -> String {
    if root == "/" || !abs.starts_with('/') {
        return path_normalize(abs);
    }

    let floor_len = if is_under_root(abs, root) {
        root.split('/').filter(|s| !s.is_empty()).count()
    } else {
        0
    };

    let mut stack: Vec<&str> = Vec::new();
    for comp in abs.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if comp == ".." {
            if stack.len() > floor_len {
                stack.pop();
            }
            // else: at the chroot floor — ".." stays put (the clamp that
            // makes `chroot("/jail"); open("/..") == "/jail"` hold).
        } else {
            stack.push(comp);
        }
    }

    let mut out = String::from("/");
    for (i, c) in stack.iter().enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(c);
    }
    out
}

/// Walk the dentry tree from the VFS root to `path` (a REAL-namespace,
/// already-normalized path), no symlink following, ".." clamped at the
/// process root. Used to find the task's root dentry for absolute-symlink
/// resolution under chroot.
fn dentry_walk_no_symlink(path: &str) -> Option<Arc<Dentry>> {
    let mut current = follow_mount(get_vfs_root()?);
    for comp in path.split('/').filter(|s| !s.is_empty() && *s != ".") {
        if comp == ".." {
            let parent = current.parent.lock().clone()?;
            current = follow_mount(parent);
            continue;
        }
        let child = current.lookup_child(comp)?;
        if child.is_negative() {
            return None;
        }
        current = follow_mount(child);
    }
    Some(current)
}

/// Unified path lookup — dentry tree traversal with mount point crossing.
///
/// This function resolves a pathname by walking the dentry tree.
/// At each level, it checks for mount points via `follow_mount()`.
///
/// # Arguments
/// - `pathname`: Path to resolve (absolute or relative)
/// - `flags`: Lookup flags (LOOKUP_FOLLOW, LOOKUP_DIRECTORY, etc.)
///
/// # Returns
/// - `Ok(VfsPath)`: Resolved path with dentry and inode
/// - `Err(errno)`: Error code
/// Lookup flags
pub const LOOKUP_FOLLOW: u32 = 0x01;    // Follow symlinks (default)
pub const LOOKUP_NOFOLLOW: u32 = 0x02;  // Don't follow final symlink

// ---------------------------------------------------------------------------
// sc29/sc30 hunt: trace failing lookups/creates under /mnt/sandbox with a
// PER-PATH budget so the init sandbox-setup noise cannot starve the
// interesting failures (appspawn child mkdir('/mnt/sandbox/100') -> ENOENT
// forever while mkdir('/mnt/sandbox') -> EEXIST one syscall earlier).
// sc29: stage=parentdir — the PARENT lookup fails; and resolution of
// 'sandbox' flips fail->ok between consecutive lookups during setup.
// ---------------------------------------------------------------------------
fn sbx_want(path: &str) -> bool {
    // App-sandbox paths only ('/mnt/sandbox/<uid>/<pkg>/...'): the
    // system-sandbox hunt is closed (sc31), and the usage_report /
    // hiview churn under /mnt/sandbox/system/... burned the trace
    // tables (600 distinct paths -> silent dropouts, sc35).
    let rest = match path.find("/mnt/sandbox/") {
        Some(i) => &path[i + "/mnt/sandbox/".len()..],
        None => return false,
    };
    let mut it = rest.split('/');
    match it.next() {
        Some(uid) => !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Budget-burn filter (sc30 lesson: the dynamic linker's library scan
/// ("/mnt/sandbox/system/usr/.../*.so", hundreds of distinct paths)
/// exhausted a 4000-line global cap in the first minutes of boot, before
/// the appspawn stage ever ran).
fn sbx_noise(path: &str) -> bool {
    path.ends_with(".so") || path.contains("/lib")
}

fn sbx_trace(kind: &str, key: &str, detail: &str) {
    static SBX_BUDGETS: Spinlock<Vec<(String, usize)>> = Spinlock::new(Vec::new());
    static SBX_TOTAL: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    // sc33 lesson: counting ATTEMPTS against the global cap let the
    // usage_report/hiview retry churn (five failed lookups per cycle,
    // thousands of cycles) exhaust 30000 before the appspawn stage —
    // while printing only ~1000 lines. Count PRINTS instead; the
    // per-path cap (4) already bounds any single path.
    let mut budgets = SBX_BUDGETS.lock();
    let mut slot: Option<&mut usize> = None;
    for (p, n) in budgets.iter_mut() {
        if p.as_str() == key {
            slot = Some(n);
            break;
        }
    }
    let n = match slot {
        Some(n) => n,
        None => {
            if budgets.len() >= 600 {
                return;
            }
            budgets.push((String::from(key), 0));
            match budgets.last_mut() {
                Some((_, n)) => n,
                None => return,
            }
        }
    };
    if *n >= 4 {
        return;
    }
    *n += 1;
    let total = SBX_TOTAL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if total > 30000 {
        return;
    }
    crate::pr_info!(
        "sbx{}[{},p{}] {} (pid {})",
        kind,
        total,
        *n,
        detail,
        crate::process::current_pid()
    );
}

/// Parent-state summary for walk traces: name, inode presence+type, mount.
fn sbx_dentry_state(d: &Dentry) -> String {
    let mnt = if d.get_mount().is_some() { "+mnt" } else { "-mnt" };
    match d.get_inode() {
        Some(i) => format!("'{}' ino={:#x} mode={:#o} {}", d.get_name(), i.ino, i.mode.bits(), mnt),
        None => format!("'{}' NO-INODE {}", d.get_name(), mnt),
    }
}

pub fn path_lookup(pathname: &str, flags: u32) -> Result<VfsPath, i32> {
    // Empty path is invalid
    if pathname.is_empty() {
        return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
    }
    crate::debug::fsw::note_walk();
    // pathcost: walk prologue bracket (normalize + root fetch + split).
    let pc_pre = crate::debug::fsw::pc_now();

    // Convert to absolute path and normalize. P1 chroot: absolute paths are
    // interpreted in the CURRENT TASK'S namespace (root prefix), and the
    // normalization floor clamps ".." at that root — a chrooted process
    // cannot lexically climb out of the jail.
    // (perf-syscall lane) Root + normalize with ZERO heap objects on
    // the common shape (not chrooted, absolute already-clean path):
    // the old sequence paid ~15 allocations per lookup — make_absolute_
    // rooted's String, THREE get_process_root() Strings (each itself a
    // Vec clone + path_normalize's two Vec<&str> collects + output
    // String), and path_normalize's output for the abs path — before
    // the walk even started. Only chrooted tasks and non-normal paths
    // take the allocating arms now.
    let rooted = process_rooted();
    // (21st successor) CHROOT FAST BASE: when the jail root is recorded
    // as a dentry (set_root_with_dentry at chroot time) and the caller's
    // path is absolute, start the walk AT the jail root and feed the raw
    // components straight into the loop — its "."/".."/trailing-slash
    // arms already carry the semantics, and the ".." clamp anchors at
    // this same dentry. Replaces the per-lookup make_absolute_rooted +
    // get_process_root + normalize_with_root allocation train AND the
    // dentry_walk_no_symlink RE-WALK of the jail prefix (lb346: walk
    // prologue averaged 66.6us over 781k walks = 52s wall, comparable to
    // the whole walk loop; every OH service is chrooted).
    let mut fast_base: Option<Arc<Dentry>> = None;
    let rooted = if rooted && pathname.starts_with('/') {
        match crate::sched::current()
            .and_then(|t| t.fs_arc())
            .and_then(|fs| fs.root_dentry())
        {
            Some(rd) => {
                fast_base = Some(rd);
                // Components come raw from pathname; the walk below starts
                // at fast_base instead of the global root.
                false
            }
            None => true,
        }
    } else {
        rooted
    };
    let abs_owned: Option<String>;
    let abs_path: &str = if pathname.starts_with('/') {
        if rooted {
            abs_owned = Some(make_absolute_rooted(pathname));
            abs_owned.as_deref().unwrap()
        } else {
            pathname
        }
    } else {
        abs_owned = Some(make_absolute(pathname));
        abs_owned.as_deref().unwrap()
    };
    let root_owned: Option<String>;
    let root_str: &str = if rooted {
        root_owned = Some(get_process_root());
        root_owned.as_deref().unwrap()
    } else {
        "/"
    };
    let norm_owned: Option<String>;
    let normalized: alloc::borrow::Cow<'_, str> = if rooted || !path_is_normalized_fast(abs_path) {
        alloc::borrow::Cow::Owned(if rooted {
            normalize_with_root(abs_path, root_str)
        } else {
            path_normalize(abs_path)
        })
    } else {
        alloc::borrow::Cow::Borrowed(abs_path)
    };

    // sc30/sc31 hunt: collect a component-by-component trail for sandbox
    // walks (the topology question — which mount each step lands in — is
    // exactly what the serial needs to answer). (perf-syscall lane)
    // Hunt instrumentation — the two sbx_want/sbx_noise byte scans ran
    // on EVERY lookup in every boot; now only on sysforensic boots.
    let sbx_tracing = crate::trace::EVENT_SYSFORENSIC.armed()
        && (sbx_want(normalized.as_ref()) || sbx_want(pathname))
        && !sbx_noise(normalized.as_ref())
        && !sbx_noise(pathname);
    let mut trail = String::new();

    // lb-lane hunt (switch_root /storage invisibility): pid 1's
    // mkdir('/storage/media') gets ENOENT although the moved tmpfs is
    // confirmed attached at the VFS root. The failure exits before the
    // final-dentry probe, so record the walk's starting identity instead:
    // VFS-root vs task-root (chroot) dentry pointers — the divergence the
    // errnos point at.
    if normalized.as_ref() == "/storage/media" || normalized.as_ref() == "/mnt/sandbox" {
    }

    // Get VFS root dentry
    // (review-s2b perf) lock-free pinned read — was the walk's only
    // remaining global-lock pair in the prologue.
    let vfs_root = get_vfs_root()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    // Start from root, follow mount. P1 chroot: also resolve the task's
    // root dentry (when chrooted) for the ".." clamp below and for absolute
    // symlink bases in follow_symlink.
    // (21st successor) CHROOT FAST BASE: with a recorded jail-root dentry
    // the walk starts THERE (no jail-prefix re-walk, no root string);
    // the same dentry anchors the ".." clamp.
    //
    // (gap-fs lane) Walk position under a reader-bank claim: `current`
    // OWNS the position dentry whenever an arm produced an Arc (miss /
    // symlink / mount / ".." hops); after a lock-free memo advance the
    // position is `current_raw` alone — kept alive by the child map (or
    // a pending retire that our claim's bank blocks from draining; see
    // the dentry reader-bank protocol). Every dentry the walk can land
    // on is reachable that way (root: mount-held/pinned; children:
    // parent map; follow_mount: mount descriptor; symlink landings:
    // tree dentries from the recursive lookup). The claim is dropped
    // before any operation that can sleep (fs lookup, symlink follow);
    // those arms materialize owned Arcs first.
    let mut current: Option<alloc::sync::Arc<Dentry>> = match fast_base {
        Some(ref rd) => Some(follow_mount(rd.clone())),
        None => Some(follow_mount(vfs_root.clone())),
    };
    let mut current_raw: *const Dentry = core::ptr::null();
    let mut claim: Option<crate::fs::dentry::WalkClaim> = None;
    let mut symlink_depth: usize = 0;
    let task_root_dentry: Option<Arc<Dentry>> = if let Some(ref rd) = fast_base {
        Some(rd.clone())
    } else if rooted {
        dentry_walk_no_symlink(root_str)
    } else {
        None
    };

    // Split into path components, skip empty ones.
    // (perf-path lane) STACK array for the common shape: the old
    // Vec<&str> collect paid a heap allocation + free on every lookup
    // (measured ~40-60 ns of the walk prologue). Paths deeper than 16
    // components spill to the allocating form.
    let mut comp_buf: [&str; 16] = ["";
        16];
    let mut comp_n: usize = 0;
    let mut spill: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    for seg in normalized.split('/').filter(|s| !s.is_empty()) {
        if spill.is_empty() && comp_n < comp_buf.len() {
            comp_buf[comp_n] = seg;
            comp_n += 1;
        } else {
            if spill.is_empty() {
                spill.extend_from_slice(&comp_buf[..comp_n]);
            }
            spill.push(seg);
        }
    }
    let components: &[&str] = if spill.is_empty() {
        &comp_buf[..comp_n]
    } else {
        &spill[..]
    };

    // sc30 hunt: count mount boundaries the walk actually crosses — the
    // sandbox paths cross at least one bind; a divergence here vs the
    // expected topology names the wrong-tree walk immediately.
    // (perf-path lane) has_mount(): lock-free presence test.
    let mut crossed: usize = if vfs_root.has_mount() { 1 } else { 0 };

    // (perf-path lane) The CURRENT dentry's inode, carried across loop
    // iterations: every hop into a child already fetched that child's
    // inode (dcache-hit refresh / iget), so the next iteration's parent
    // dir+search checks reuse it instead of re-taking the dentry inode
    // lock + Arc clone. (gap-fs lane) now a RAW pointer — valid only
    // while the walk claim is held; arms that drop the claim null it
    // and the next iteration re-fetches through the mirror.
    // INV-VFS-WALK-3: the carried inode is OWNED, never a raw mirror.
    // A raw mirror held across the claim-drop windows (miss arm,
    // symlink follow — both can sleep) raced the retirement drain: the
    // drain frees parked inodes once every reader bank reads zero, and
    // the next iteration then cloned the stale raw — an Arc clone on
    // freed-and-reused memory (the strong-count-underflow ud2 of the
    // OH-boot path_lookup panic family). One owned Arc carried across
    // iterations pays one clone per position fetch and removes the
    // whole class.
    let mut cur_ino: Option<alloc::sync::Arc<crate::fs::inode::Inode>> = None;

    crate::debug::fsw::pc_add(&crate::debug::fsw::WALK_PRE_NS, pc_pre);
    let pc_loop = crate::debug::fsw::pc_now();

    for (ci, component) in components.iter().enumerate() {
        // pathcost: one count per walked component (divisor for A-D).
        if pc_loop != 0 {
            crate::debug::fsw::WALK_COMP_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        // NAME_MAX check (review 5.5): components longer than 255 bytes can
        // never exist on any of our filesystems — fail with ENAMETOOLONG
        // instead of truncating into u8 name_len fields downstream.
        if component.len() > NAME_MAX {
            return Err(-(errno::constants::ENAMETOOLONG));
        }

        // (gap-fs lane) (Re)acquire the reader claim for this iteration
        // (an arm that could sleep dropped it) and refresh the raw
        // position from the owned Arc.
        if claim.is_none() {
            claim = Some(crate::fs::dentry::WalkClaim::acquire());
            current_raw = Arc::as_ptr(
                current.as_ref().expect("walk position dentry"),
            );
        }
        let cl = claim.as_ref().unwrap();
        // SAFETY: current_raw is protected by the claim (see the dentry
        // reader-bank protocol); it is non-null (set from a live Arc or
        // a memo-slot hit the same protocol validates).
        // (INV-VFS-WALK-1: the path-walk's raw-position family — every
        // &Dentry/&Inode deref in this walk (current_raw, child_raw,
        // ino_ptr, the memo-slot hits) holds a WalkClaim that blocks
        // the retirement drain, or is refreshed from a live owned Arc;
        // the *_arc_from_raw adopts ride INV-DENTRY-ADOPT-1. All walk
        // rows in this file ride this contract.)
        let cur_d: &Dentry = crate::fs::edges::raw_ref(current_raw);

        // ENOTDIR (Linux link_path_walk): `current` must be a directory to
        // walk INTO the next component — a regular file / FIFO / device in
        // the middle of a path fails with ENOTDIR, not ENOENT (LTP
        // chmod06 "t_file/tfile_3" expects ENOTDIR).
        // DAC: search (x) permission is required on every directory we
        // traverse through (Linux checks MAY_EXEC per component).
        // (perf-path lane) the carried inode from the previous iteration
        // removes the per-component get_inode lock pair; (gap-fs lane)
        // the first fetch of a position goes through the lock-free inode
        // pointer mirror instead.
        let pc_a = crate::debug::fsw::pc_now();
        if cur_ino.is_none() {
            cur_ino = cur_d.get_inode();
        }
        if let Some(ref cur_inode) = cur_ino {
            if !cur_inode.mode.is_directory() {
                return Err(errno::Errno::NotADirectory.as_neg_i32());
            }
            if !crate::fs::permission::inode_permission(cur_inode, crate::fs::permission::MAY_EXEC) {
                return Err(errno::Errno::PermissionDenied.as_neg_i32());
            }
        }
        crate::debug::fsw::pc_add(&crate::debug::fsw::WALK_A_NS, pc_a);

        // Skip "." — current directory
        if *component == "." {
            continue;
        }

        // Handle ".." — parent directory. The floor normalization above
        // already removed ".." components, so this arm is defense-in-depth;
        // it additionally clamps at the PROCESS root dentry (chroot) so a
        // stray ".." can never walk out of the jail via the dentry tree.
        if *component == ".." {
            if let Some(ref root_d) = task_root_dentry {
                if core::ptr::eq(current_raw, Arc::as_ptr(root_d)) {
                    continue; // at (task) root, stay
                }
            }
            let at_root = {
                let name = cur_d.name.lock();
                name.as_str() == "/"
            };
            if at_root {
                // Already at root, stay
                continue;
            }
            let parent_opt = cur_d.parent.lock().clone();
            match parent_opt {
                Some(p) => {
                    // Go to parent, then follow mount (for mount point traversal)
                    let landed = follow_mount(p);
                    current_raw = Arc::as_ptr(&landed);
                    current = Some(landed);
                    // (gap-fs lane) landed dentry's inode not carried.
                    cur_ino = None;
                }
                None => {
                    // No parent (shouldn't happen), stay
                    continue;
                }
            }
            continue;
        }

        // Look up child in dentry tree
        // (gap-fs lane) lock-free under the reader claim: memo hit path
        // = version check + per-slot seqlock pair + one name compare —
        // no lock pair, no Arc traffic; miss falls to the locked map
        // lookup and refills the memo for the next walk.
        let pc_b = crate::debug::fsw::pc_now();
        let mut found: Option<*const Dentry> = cur_d.lookup_child_walk(cl, component);
        // (21st successor) STALE negative memo normalization: the parent
        // mutated since the memo was inserted (its mut_gen moved past the
        // child's stamp). Detach and re-resolve from the filesystem — the
        // reference kernel drops negative dentries on every parent
        // mutation; ours refreshes lazily on the next walk.
        // (25th successor) the stale case must reach the MISS arm below,
        // exactly like the pre-3f377d13 `None` it replaced: returning a
        // null pointer from this match fell straight into the dcache-hit
        // deref (`&*child_raw` + is_negative()) and panicked at NULL+0x98
        // (lb357, first negstale of the boot). Rewriting `found` to None
        // keeps the routing the old Option-based code had.
        // (stress-port r6 validation: the same fix landed independently
        // as 87c51458; negstorm 8w+16w rc=0, 568,699 stale hits clean.)
        if let Some(p) = found {
            // SAFETY: p is protected by the claim (memo/map-held).
            if (crate::fs::edges::raw_ref(p)).is_negative() && crate::debug::fsw::negmemo_on() {
                // The stamp lives on the parent's INODE (shared across
                // bind-mount aliases) — carried here in cur_inode_raw.
                let parent_gen = if let Some(ref i) = cur_ino {
                    i.dir_mut_gen_load()
                } else {
                    match cur_d.get_inode_fast() {
                        Some(i) => i.dir_mut_gen_load(),
                        None => 0,
                    }
                };
                if (crate::fs::edges::raw_ref(p)).neg_gen_load() != parent_gen {
                    // STALE memo: the parent mutated since the memo was
                    // inserted (through this dentry OR any bind alias).
                    // Detach and re-resolve from the filesystem — the
                    // reference kernel drops negative dentries on every
                    // parent mutation; ours refreshes lazily here.
                    crate::debug::fsw::note_negstale();
                    cur_d.remove_child(component);
                    found = None;
                }
            }
        }
        // (scan3) procfs pid-dir revalidation (Linux proc_flush_task /
        // d_revalidate shape): a cached POSITIVE dentry for /proc/<pid>
        // or /proc/<tgid>/task/<tid> outlives its task — nothing dropped
        // it at free_pid time, and the walk answered from the dentry tree
        // without re-asking procfs. Observable contract break: access(2)
        // kept reporting success for a dead pid forever while stat(2)
        // (whose procfs getattr consults the pid table) answered ENOENT
        // on the very same path. LTP tgkill03 polls access() after
        // pthread_join; one lookup landing inside the exit window
        // (join wake → free_pid, measured 12µs..12ms) poisoned the
        // dentry for the whole test budget. Fix: on a procfs pid-shape
        // cache hit, verify the pid is still alive; a stale child is
        // detached and re-resolved through the filesystem, which answers
        // ENOENT via is_valid_pid. Scope: pid-shape inodes only
        // (private_data None, ino < 10000 — pid dirs and task-dir tid
        // aliases both use ino == pid; synthetic pid*10000+off dirs are
        // unreachable once their pid dir dies, and pid values ≥ 10000
        // are skipped to avoid ino aliasing with the offset ranges).
        // Non-procfs walks pay exactly one fs_id compare here.
        if let Some(p) = found {
            // SAFETY: p is protected by the claim (memo/map-held).
            let child = crate::fs::edges::raw_ref(p);
            if !child.is_negative() {
                // SAFETY: raw mirror read under the walk claim (same
                // contract as inode_ptr_walk's callers below); the claim
                // blocks the drain, no Arc traffic on the hot path.
                let ino_ptr = child.inode_ptr_walk(cl);
                if !ino_ptr.is_null() {
                    // SAFETY: non-null and claim-protected (see above).
                    let inode = crate::fs::edges::raw_ref(ino_ptr);
                    if inode.fs_id == crate::fs::inode::FS_ID_PROCFS
                        && inode.private_data.is_none()
                        && inode.ino < 10000
                        && inode.ino != 1 // procfs sb root (ino 1) is not a pid dir
                        && !crate::fs::procfs::pid::is_valid_pid(inode.ino)
                    {
                        cur_d.remove_child(component);
                        found = None;
                    }
                }
            }
        }
        let child_raw: *const Dentry = match found {
            Some(p) => p,
            None => {
                // Not in dentry cache — ask the filesystem to look it up.
                // (gap-fs lane) this arm can sleep (fs lookup / iget):
                // materialize the owned position Arc, drop the claim.
                crate::debug::fsw::pc_add(&crate::debug::fsw::WALK_B_NS, pc_b);
                cur_ino = None;
                current = Some(match current.take() {
                    Some(a) => a,
                    // SAFETY: current_raw is protected by the claim held
                    // by `claim` (still alive — dropped below, AFTER this
                    // strong-count increment).
                    None => crate::fs::dentry::dentry_arc_from_raw(current_raw),
                });
                drop(claim.take());
                let pc_m = crate::debug::fsw::pc_now();
                crate::debug::fsw::note_walk_miss();
                let cur_now = current.as_ref().unwrap();
                let dir_inode = match cur_now.get_inode() {
                    Some(i) => i,
                    None => {
                        if sbx_tracing {
                            sbx_trace(
                                "walk",
                                &format!("NOINODE {}", normalized),
                                &format!(
                                    "'{}' parent dentry NO INODE at '{}' | state {} | crossed={} | trail={}",
                                    normalized,
                                    component,
                                    sbx_dentry_state(&**cur_now),
                                    crossed,
                                    trail
                                ),
                            );
                        }
                        return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
                    }
                };
                let ops = dir_inode.ops.as_ref()
                    .ok_or(errno::Errno::NotADirectory.as_neg_i32())?;

                // INV-VFSOPS-1 dispatchers below carry the fs callbacks;
                // unsupported errno is ENOTDIR for both (the original
                // fn-None branches).
                {
                    // Call lookup to get inode number
                    let ino = match ops.call_lookup(
                        &*dir_inode,
                        component.as_bytes(),
                        Err(errno::Errno::NotADirectory),
                    ) {
                        Ok(ino) => ino,
                        Err(e) => {
                                    // (21st successor) Bounded negative-lookup
                                    // memo, reference-dcache parity: existence
                                    // probes re-scanned the WHOLE directory on
                                    // every miss (the OH boot's ENOENT storm
                                    // paid the full ext4 dir walk per probe).
                                    // Cache the ENOENT as a negative child,
                                    // stamped with the parent's content
                                    // generation: any later mutation through
                                    // the parent (create/unlink/rename/...)
                                    // invalidates it, the per-parent cap bounds
                                    // the heap (the old uncached-negative
                                    // objection), and only mutation-only
                                    // filesystems (ext4) participate — dynamic
                                    // filesystems' content changes without VFS
                                    // mutations (pid reuse in procfs!). With
                                    // negmemo off this stays the pure re-scan
                                    // it always was.
                                    if e == errno::Errno::NoSuchFileOrDirectory {
                                        crate::debug::fsw::note_walk_miss_enoent();
                                        // ext4-only gate: ops.lookup IS
                                        // ext4_lookup's fn pointer for ext4
                                        // directories (dynamic filesystems
                                        // never memo).
                                        if crate::debug::fsw::negmemo_on()
                                            && ops.lookup == Some(crate::fs::ext4::ext4_lookup)
                                        {
                                            let pgen = dir_inode.dir_mut_gen_load();
                                            cur_now.memo_negative(component, pgen);
                                        }
                                    }
                                    if sbx_tracing {
                                        sbx_trace(
                                            "walk",
                                            &format!("FS {}", normalized),
                                            &format!(
                                                "'{}' fs lookup '{}' -> {} | parent {} | crossed={} | trail={}",
                                                normalized,
                                                component,
                                                e.as_neg_i32(),
                                                sbx_dentry_state(&**cur_now),
                                                crossed,
                                                trail
                                            ),
                                        );
                                    }
                                    return Err(e.as_neg_i32());
                                }
                    };

                    // Call iget to instantiate the VFS Inode
                    let child_inode = ops
                        .call_iget(
                            &*dir_inode,
                            component.as_bytes(),
                            ino,
                            Err(errno::Errno::NotADirectory),
                        )
                        .map_err(|e| e.as_neg_i32())?;

                    // Create new dentry and cache it
                    let name = String::from(*component);
                    let d = Arc::new(Dentry::new(name.clone()));
                    d.set_inode(child_inode.clone());
                    d.set_parent(cur_now.clone());
                    cur_now.add_child(name.clone(), d.clone());

                    // Add to icache (clone: the symlink-check hint below
                    // still needs the Arc)
                    crate::fs::inode::icache_add(child_inode.clone());

                    // Move to child, follow mount, follow symlink
                    let hopped = d.has_mount();
                    if hopped {
                        crossed += 1;
                    }
                    current = Some(follow_mount(d));
                    // (perf-path lane) carry the iget'd inode across the
                    // iteration boundary (no mount hop = current IS d).
                    // (gap-fs lane) claim is dropped here; the next
                    // iteration refetches through the mirror.
                    if sbx_tracing {
                        trail.push_str(&format!(
                            "{}{}={} ",
                            component,
                            if hopped { "*" } else { "" },
                            current.as_ref().unwrap().get_name()
                        ));
                    }
                    // Respect LOOKUP_NOFOLLOW on the final component here as
                    // well — lstat must not depend on dentry cache state.
                    // (perf-syscall lane) the fresh inode is in hand — no
                    // mount hop means current IS the child we iget'd.
                    let is_last = ci == components.len() - 1;
                    if is_last && (flags & LOOKUP_NOFOLLOW) != 0 {
                        // Don't follow symlink on the final component
                    } else {
                        let pre_ptr = Arc::as_ptr(current.as_ref().unwrap()) as usize;
                        let hint = if hopped { None } else { Some(&child_inode) };
                        let landed =
                            follow_symlink_hinted(current.clone().unwrap(), hint, &mut symlink_depth)?;
                        // A symlink follow landed elsewhere: its inode was
                        // not fetched (perf-path carried-inode discipline).
                        if Arc::as_ptr(&landed) as usize != pre_ptr {
                            // landed elsewhere — carried inode invalid
                        }
                        current = Some(landed);
                    }
                    crate::debug::fsw::pc_add(&crate::debug::fsw::WALK_MISSCOST_NS, pc_m);
                    continue;
                }
            }
        };

        // ---- dcache hit ----
        crate::debug::fsw::pc_add(&crate::debug::fsw::WALK_B_NS, pc_b);
        // SAFETY: child_raw came from lookup_child_walk under the claim
        // (memo slot or the child map — the claim pins its lifetime).
        let c: &Dentry = crate::fs::edges::raw_ref(child_raw);
        // Negative dentry — file known not to exist
        if c.is_negative() {
            crate::debug::fsw::note_neghit();
            if sbx_tracing {
                sbx_trace(
                    "walk",
                    &format!("NEG {}", normalized),
                    &format!(
                        "'{}' NEG-dentry at '{}' | parent {} | crossed={} | trail={}",
                        normalized,
                        component,
                        sbx_dentry_state(cur_d),
                        crossed,
                        trail
                    ),
                );
            }
            // datatap (el2/100 hunt): the negative cache has NO
            // invalidation on parent mutation, so a stale NEG entry
            // permanently hides freshly created files. Name hits
            // under /data so the dt boot can attribute each
            // "invisible" dir to either this cache or a real
            // on-disk absence.
            if crate::trace::EVENT_DATATAP.armed() {
                let mut prefix = String::new();
                for c2 in components.iter().take(ci + 1) {
                    prefix.push('/');
                    prefix.push_str(c2);
                }
                if prefix.starts_with("/data/") {
                    crate::pr_warn!(
                        "apptap negdentry hit '{}' (cached ENOENT, pid {})",
                        prefix,
                        crate::process::current_pid()
                    );
                }
            }
            return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
        }
        // Check icache for fresh inode data
        // (perf-syscall lane) skip the set_inode lock+Arc swap
        // when the icache hands back the SAME inode the dentry
        // already holds — a no-op replace that still took the
        // inode spinlock and churned the Arc refcount on every
        // walk of every cached component.
        // (perf-path lane) generation guard: the identity mapping
        // (ino, fs_id) -> Arc only changes when icache membership
        // changes, and every membership change bumps icache's
        // generation. While the dentry's stamp matches the current
        // generation, the cached Arc IS the icache's object — the
        // global-lock icache_lookup is skipped entirely (it cost a
        // lock pair + Arc churn on EVERY hit of EVERY walk).
        // (gap-fs lane) the cached inode is a raw pointer through
        // the mirror; only an identity change pays the Arc swap.
        let pc_c = crate::debug::fsw::pc_now();
        // INV-VFS-WALK-3: the child's inode is owned here too — the
        // gen revalidation swaps the owned Arc in place, and the raw
        // mirror is gone from this loop entirely.
        let mut child_ino: Option<alloc::sync::Arc<crate::fs::inode::Inode>> = c.get_inode();
        let gen_now = crate::fs::inode::icache_regen();
        if c.get_inode_gen() != gen_now {
            if let Some(ref cached) = child_ino {
                if let Some(fresh) = crate::fs::inode::icache_lookup(cached.ino, cached.fs_id) {
                    if !Arc::ptr_eq(&fresh, cached) {
                        c.set_inode(alloc::sync::Arc::clone(&fresh));
                        child_ino = Some(fresh);
                    }
                }
            }
            // Stamp whatever verdict this slow path reached; a
            // later change bumps the generation again.
            c.set_inode_gen(crate::fs::inode::icache_regen());
        }
        crate::debug::fsw::pc_add(&crate::debug::fsw::WALK_C_NS, pc_c);
        crate::debug::fsw::note_walk_hit();

        // Follow mount point at child, then follow symlink
        // (perf-path lane) has_mount() keeps the common no-mountpoint
        // case at one Relaxed load; follow_mount (lock + Arc clone) only
        // runs when there is actually a mount to follow.
        // (gap-fs lane) the no-hop advance is a RAW pointer move — no
        // Arc clone, no refcount traffic; the mount-hop arm materializes
        // (rare).
        let pc_d = crate::debug::fsw::pc_now();
        let hopped = c.has_mount();
        if hopped {
            crossed += 1;
        }
        if hopped {
            // SAFETY: child_raw protected by the claim (see above).
            let child_arc = crate::fs::dentry::dentry_arc_from_raw(child_raw);
            let landed = follow_mount(child_arc);
            current_raw = Arc::as_ptr(&landed);
            current = Some(landed);
            cur_ino = None;
        } else {
            // INV-VFS-WALK-2 (single ownership): the position Arc is
            // owned from here on — the no-hop advance materializes
            // instead of leaving a raw-only position. The raw-only
            // state made every later adopt (miss arm, symlink follow,
            // tail) bet the dentry outlives the claim, and any hole in
            // the reader-bank retire protocol (a release path the park
            // does not cover) turns that bet into an Arc clone on
            // freed memory — the strong-count-underflow ud2 in the
            // OH-boot path_lookup panic family. One atomic inc per
            // walked component is the price of an ownership rule that
            // has no exceptions.
            let child_arc = crate::fs::dentry::dentry_arc_from_raw(child_raw);
            current_raw = child_raw;
            current = Some(child_arc);
            // (perf-path lane) hit arm already fetched the child's inode.
            cur_ino = child_ino;
        }
        if sbx_tracing {
            trail.push_str(&format!(
                "{}{}={} ",
                component,
                if hopped { "*" } else { "" },
                crate::fs::edges::raw_ref(current_raw).get_name()
            ));
        }
        // If LOOKUP_NOFOLLOW and this is the last component, skip symlink resolution
        // (perf-path lane) the owned child inode makes the is-symlink
        // test one deref; only a real follow drops the claim (the
        // follow can read the target, i.e. sleep).
        let is_last = ci == components.len() - 1;
        let is_symlink = !hopped
            && cur_ino
                .as_ref()
                .is_some_and(|i| i.mode.is_symlink());
        if is_last && (flags & LOOKUP_NOFOLLOW) != 0 {
            // Don't follow symlink on the final component
        } else if is_symlink {
            let inode_arc = match cur_ino.take() {
                Some(a) => a,
                None => match c.get_inode() {
                    // The owned carry was cleared by an earlier arm —
                    // fetch under the lock (the claim is still held).
                    Some(a) => a,
                    None => {
                        return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())
                    }
                },
            };
            let d_arc = match current.take() {
                Some(a) if Arc::as_ptr(&a) == current_raw => a,
                // SAFETY: current_raw protected by the claim (still held —
                // dropped below, after this increment).
                _ => crate::fs::dentry::dentry_arc_from_raw(current_raw),
            };
            cur_ino = None;
            drop(claim.take());
            let pre_ptr = Arc::as_ptr(&d_arc) as usize;
            let landed =
                follow_symlink_hinted(d_arc, Some(&inode_arc), &mut symlink_depth)?;
            // Symlink follow landed elsewhere: drop the carried inode
            // (perf-path discipline — its inode was not fetched).
            current = Some(landed);
            // (claim is None: the next iteration / the tail re-claims and
            // refreshes current_raw from the owned Arc.)
            let _ = pre_ptr;
        }
        crate::debug::fsw::pc_add(&crate::debug::fsw::WALK_D_NS, pc_d);
    }
    crate::debug::fsw::pc_add(&crate::debug::fsw::WALK_LOOP_NS, pc_loop);
    let pc_tail = crate::debug::fsw::pc_now();

    // (gap-fs lane) An arm may have dropped the claim on the final
    // component (symlink follow); re-acquire for the tail reads.
    if claim.is_none() {
        claim = Some(crate::fs::dentry::WalkClaim::acquire());
        current_raw = Arc::as_ptr(
            current.as_ref().expect("walk position dentry"),
        );
    }
    let cl = claim.as_ref().unwrap();
    // SAFETY: protected by the claim (see the protocol).
    let dentry_d: &Dentry = crate::fs::edges::raw_ref(current_raw);

    // Build VfsPath from final dentry — BOTH owned Arcs: the position
    // from the loop, the inode carried owned (INV-VFS-WALK-3) or
    // fetched under the lock when an arm cleared it.
    let inode = match cur_ino.take() {
        Some(i) => i,
        None => match dentry_d.get_inode() {
            Some(i) => i,
            None => {
                if sbx_tracing {
                    sbx_trace(
                        "walk",
                        &format!("FINAL {}", normalized),
                        &format!(
                            "'{}' FINAL dentry no inode | state {} | crossed={} | trail={}",
                            normalized,
                            sbx_dentry_state(dentry_d),
                            crossed,
                            trail
                        ),
                    );
                }
                return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
            }
        },
    };
    let dentry: Arc<Dentry> = match current.take() {
        Some(a) if Arc::as_ptr(&a) == current_raw => a,
        // SAFETY: protected by the claim.
        _ => crate::fs::dentry::dentry_arc_from_raw(current_raw),
    };
    drop(claim.take());

    // POSIX/Linux path resolution: a TRAILING SLASH demands a directory —
    // "file/" on a regular file is ENOTDIR, never a silent success (Linux
    // link_path_walk; LTP acct01 "./tmpfile/" case).
    if pathname.ends_with('/')
        && pathname.len() > 1
        && !inode.mode.is_directory()
    {
        return Err(errno::Errno::NotADirectory.as_neg_i32());
    }
    crate::debug::fsw::pc_add(&crate::debug::fsw::WALK_TAIL_NS, pc_tail);

    Ok(VfsPath {
        dentry: Some(dentry),
        mnt: None,
        inode: Some(inode),
    })
}

/// Follow symbolic link: if dentry's inode is a symlink, resolve its target.
/// `depth` tracks nesting to prevent loops (max 40, the reference's
/// MAXSYMLINKS).
///
/// ITERATIVE on the chain shape that matters: when a link body's LAST
/// component lands on another symlink, the outer loop re-examines the
/// landing — a mutual A<->B loop burns O(1) stack. The recursive version
/// pushed two frames per hop (wrapper + body walk) and a 40-hop loop
/// overflowed the 16 KiB task stack before the ELOOP cap could fire (LTP
/// acct01's test_file_eloop pair — and the whole scan chunk behind it
/// wedged on the buddy lock the killed task leaked). Recursion remains
/// only for a symlink in the MIDDLE of a link body (nested expansion,
/// bounded by the same depth cap).
///
/// The old `remaining` parameter is gone: no frame ever walked it (the
/// main walk re-enters its own loop for the original tail after the
/// symlink lands) — it only travelled down the recursion.
fn follow_symlink_hinted(
    dentry: alloc::sync::Arc<Dentry>,
    inode_hint: Option<&alloc::sync::Arc<crate::fs::inode::Inode>>,
    depth: &mut usize,
) -> Result<alloc::sync::Arc<Dentry>, i32> {
    // Loop-invariant anchors, resolved once: the VFS root and the task's
    // root dentry (absolute symlink base + the ".." clamp anchor).
    let vfs_root = VFS_STATE.lock().root_dentry.clone()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    let task_root_dentry: Arc<Dentry> = {
        let root = get_process_root();
        if root == "/" {
            vfs_root.clone()
        } else {
            let rooted = normalize_with_root(&root, &root);
            dentry_walk_no_symlink(&rooted).unwrap_or_else(|| vfs_root.clone())
        }
    };

    let mut current = dentry;
    let mut hint: Option<alloc::sync::Arc<crate::fs::inode::Inode>> =
        inode_hint.map(|a| alloc::sync::Arc::clone(a));

    loop {
        // Fast path: symlink test through a borrow — no Arc clone on the
        // not-a-symlink landing (the overwhelmingly common case).
        let is_symlink = match hint.as_ref() {
            Some(i) => i.mode.is_symlink(),
            None => current
                .get_inode()
                .map(|i| i.mode.is_symlink())
                .unwrap_or(false),
        };
        if !is_symlink {
            return Ok(current);
        }
        // Slow path (symlink): materialize the owned Arc.
        let inode_owned: alloc::sync::Arc<crate::fs::inode::Inode> = match hint.take() {
            Some(a) => a,
            None => match current.get_inode() {
                Some(i) => i,
                None => return Ok(current),
            },
        };
        let inode = &*inode_owned;

        // /proc/[pid]/ns/<kind> magic link: TERMINAL for path resolution —
        // the readlink target "<kind>:[<inum>]" is an nsfs identifier, not a
        // walkable path (Linux nd_jump_link: opening the link yields an nsfd;
        // walking the string is always wrong). Return the link dentry itself;
        // file_open recognizes the (pid, kind) inode and builds the ns fd.
        // Without this, open("/proc/self/ns/mnt") ENOENTs — OH's beget then
        // loses InitDefaultNamespace/EnterDefaultNamespace and init stays
        // stuck inside the sandbox after its pivot_root (the lb-lane
        // /storage-invisibility root cause).
        if inode.fs_id == crate::fs::inode::FS_ID_PROCFS && inode.private_data.is_none() {
            let pid_val = inode.ino / 10000;
            let rem = inode.ino % 10000;
            if crate::fs::procfs::pid::is_valid_pid(pid_val)
                && rem >= crate::fs::procfs::NS_LINK_INO_OFF
                && rem < crate::fs::procfs::NS_LINK_INO_OFF + 6
            {
                return Ok(current);
            }
        }

        // /proc/[pid]/fd/N magic link: resolution goes straight to the target
        // descriptor's dentry, never through the target path STRING — the
        // printed path is stale for unlinked files (O_TMPFILE linkat, LTP
        // open14/openat03) and unwalkable for pipes/sockets. This mirrors
        // Linux proc magic-link semantics (nd_jump_link).
        if inode.fs_id == crate::fs::inode::FS_ID_PROCFS && inode.private_data.is_none() {
            let pid_val = inode.ino / 10000;
            let rem = inode.ino % 10000;
            if crate::fs::procfs::pid::is_valid_pid(pid_val)
                && rem >= crate::fs::procfs::FD_LINK_INO_OFF
                && rem < crate::fs::procfs::FD_LINK_INO_OFF + 1024
            {
                if let Some(file) = crate::fs::procfs::pid::get_fd_file(
                    pid_val,
                    (rem - crate::fs::procfs::FD_LINK_INO_OFF) as u32,
                ) {
                    // dentry written once at open; accessor handles it.
                    let target = file.get_dentry().cloned();
                    if let Some(d) = target {
                        // Unlinked-while-open (O_TMPFILE, or any fd surviving
                        // an unlink): vfs_unlink strips the dentry's inode to
                        // keep readdir honest, but the DESCRIPTOR still pins
                        // the inode — exactly like Linux's unhashed-but-live
                        // dentry. A magic-link walk referencing this fd
                        // re-attaches the live inode so linkat/chmod/stat
                        // through /proc/[pid]/fd/N work on the real file.
                        if d.get_inode().is_none() {
                            // inode written once at open; accessor handles it.
                            let live = file.get_inode().cloned();
                            if let Some(inode_arc) = live {
                                d.set_inode(inode_arc);
                                d.clear_negative();
                            }
                        }
                        *depth += 1;
                        if *depth > crate::config::MAX_SYMLINKS {
                            return Err(errno::Errno::TooManySymbolicLinks.as_neg_i32());
                        }
                        return Ok(follow_mount(d));
                    }
                }
                // No dentry (pipe/socket/anon inode) or task gone: fall
                // through to the string-based walk below, which reports
                // ENOENT for the unwalkable target — same observable errno
                // as Linux for these.
            }
        }

        *depth += 1;
        // Linux MAXSYMLINKS = 40 (review 5.1: was 8, rejecting deep-but-legal
        // symlink chains that glibc/coreutils happily create).
        if *depth > crate::config::MAX_SYMLINKS {
            return Err(errno::Errno::TooManySymbolicLinks.as_neg_i32());
        }

        // Read symlink target. Heap-allocate the buffer: nothing on this
        // walk's stack scales with the body length or the chain depth.
        let mut target_buf = alloc::vec![0u8; 4096];
        let target_len = inode.op_readlink(&mut target_buf);
        if target_len <= 0 {
            return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
        }

        let target = core::str::from_utf8(&target_buf[..target_len as usize])
            .map_err(|_| errno::Errno::InvalidArgument.as_neg_i32())?;

        // Resolve target path relative to the symlink's parent directory.
        // P1 chroot: an ABSOLUTE symlink target is interpreted in the CURRENT
        // TASK'S namespace (Linux: absolute symlinks resolve from nd->root, not
        // the global root). Walk the (normalized) root prefix to its dentry;
        // ".." inside the target is clamped at that dentry below.
        let base = if target.starts_with('/') {
            // Absolute symlink — start from the task's root
            follow_mount(task_root_dentry.clone())
        } else {
            // Relative symlink — start from symlink's parent
            let parent_opt = current.parent.lock().clone();
            match parent_opt {
                Some(p) => follow_mount(p),
                None => follow_mount(task_root_dentry.clone()),
            }
        };

        // Parse target path components
        let target_components: Vec<&str> = target
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();

        let mut walk = base;
        let last_body = target_components.len().saturating_sub(1);
        for (bi, component) in target_components.iter().enumerate() {
            // ENOTDIR: same rule as the path_lookup main loop — every
            // component source during symlink-body resolution must be a
            // directory.
            if let Some(ref cur_inode) = walk.get_inode() {
                if !cur_inode.mode.is_directory() {
                    return Err(errno::Errno::NotADirectory.as_neg_i32());
                }
            }

            // DAC (B4): resolving a symlink body walks directories the caller
            // never named.  Linux checks search (MAY_EXEC) permission on every
            // directory traversed during symlink expansion, exactly like the
            // path_lookup main loop above; without this, a world-readable
            // symlink pointing into a 0700 directory bypassed the traversal
            // check entirely (open /link succeeded where open /dir/file got
            // EACCES).  Nested symlinks re-enter follow_symlink and hit the
            // same check on their own walks.
            if let Some(ref dir_inode) = walk.get_inode() {
                if !crate::fs::permission::inode_permission(dir_inode, crate::fs::permission::MAY_EXEC) {
                    return Err(errno::Errno::PermissionDenied.as_neg_i32());
                }
            }

            if *component == ".." {
                // Clamp at the task root (chroot) — an absolute symlink like
                // "/../../etc" must not climb out of the jail.
                if Arc::ptr_eq(&walk, &task_root_dentry) {
                    continue;
                }
                let parent_opt = walk.parent.lock().clone();
                match parent_opt {
                    Some(p) => walk = follow_mount(p),
                    None => {}
                }
                continue;
            }

            // Look up in dentry cache or ask filesystem
            let child = match walk.lookup_child(component) {
                Some(c) => {
                    // Negative dentry — file known not to exist
                    if c.is_negative() {
                        return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
                    }
                    // Check icache for fresh inode data
                    // (perf-syscall lane) skip the set_inode lock+Arc swap
                    // when the icache hands back the SAME inode the dentry
                    // already holds — a no-op replace that still took the
                    // inode spinlock and churned the Arc refcount on every
                    // walk of every cached component.
                    if let Some(ref cached_inode) = c.get_inode() {
                        if let Some(fresh) = crate::fs::inode::icache_lookup(cached_inode.ino, cached_inode.fs_id) {
                            if !alloc::sync::Arc::ptr_eq(&fresh, cached_inode) {
                                c.set_inode(fresh);
                            }
                        }
                    }
                    c
                }
                None => {
                    let dir_inode = walk.get_inode()
                        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
                    let ops = dir_inode.ops.as_ref()
                        .ok_or(errno::Errno::NotADirectory.as_neg_i32())?;

                    // INV-VFSOPS-1 dispatchers; unsupported errno is ENOTDIR
                    // for both (the original fn-None branches).
                    let ino = match ops.call_lookup(
                        &*dir_inode,
                        component.as_bytes(),
                        Err(errno::Errno::NotADirectory),
                    ) {
                        Ok(ino) => ino,
                        Err(e) => {
                            // No negative-dentry caching on ENOENT
                            // (same unbounded-leak reasoning as the
                            // other path-walk variant).
                            return Err(e.as_neg_i32());
                        }
                    };
                    let child_inode = ops
                        .call_iget(
                            &*dir_inode,
                            component.as_bytes(),
                            ino,
                            Err(errno::Errno::NotADirectory),
                        )
                        .map_err(|e| e.as_neg_i32())?;
                    let name = String::from(*component);
                    let d = alloc::sync::Arc::new(Dentry::new(name.clone()));
                    d.set_inode(child_inode.clone());
                    d.set_parent(walk.clone());
                    walk.add_child(name.clone(), d.clone());
                    crate::fs::inode::icache_add(child_inode.clone());
                    let d_arc = follow_mount(d);
                    // A symlink in the MIDDLE of the body (NOT the last
                    // component): resolve it now (the next body component
                    // walks under its target). Depth-capped recursion, no
                    // tail threading. The LAST body component is left to
                    // the outer loop — that is what keeps mutual A<->B
                    // loops O(1) on the stack.
                    if bi != last_body
                        && d_arc
                            .get_inode()
                            .map(|i| i.mode.is_symlink())
                            .unwrap_or(false)
                    {
                        walk = follow_symlink_hinted(d_arc, None, depth)?;
                        continue;
                    }
                    walk = d_arc;
                    continue;
                }
            };
            // A symlink in the MIDDLE of the body (dcache hit): resolve it
            // now, same as the miss arm above.
            let mid_symlink = child
                .get_inode()
                .map(|i| i.mode.is_symlink())
                .unwrap_or(false);
            walk = follow_mount(child);
            if mid_symlink && bi != last_body {
                walk = follow_symlink_hinted(walk, None, depth)?;
            }
        }

        // The body walked: the landing may itself be a symlink (the body's
        // last component) — the loop top follows it with O(1) stack, which
        // is what mutual A<->B loops ride.
        current = walk;
    }
}

/// Lookup parent directory and extract final component
///
/// Splits a path into (parent_dir, filename)
/// For example: "/usr/bin/ls" -> ("/usr/bin", "ls")
pub fn path_parent_and_name(path: &str) -> Result<(String, String), i32> {
    let normalized = path_normalize(path);

    if normalized == "/" || normalized.is_empty() {
        return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
    }

    // Find last '/'
    if let Some(idx) = normalized.rfind('/') {
        let (parent, name): (&str, &str) = if idx == 0 {
            ("/", &normalized[1..])
        } else {
            (&normalized[..idx], &normalized[idx + 1..])
        };

        if name.is_empty() {
            return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
        }

        return Ok((String::from(parent), String::from(name)));
    }

    // No '/' found, relative path with single component
    Ok((get_cwd(), normalized))
}

// ============================================================================
// Unified Directory Operations (using inode_operations)
// ============================================================================

/// Lookup parent directory path and return its VfsPath with inode
///
/// Check MAY_WRITE permission on a parent inode for directory modification operations.
fn check_parent_write_permission(parent_inode: &Inode) -> Result<(), i32> {
    let cred = if let Some(task) = crate::sched::current() {
        task.cred().clone()
    } else {
        crate::process::task::Cred::new_init()
    };
    if !crate::fs::permission::generic_permission(
        parent_inode,
        crate::fs::permission::MAY_WRITE, &cred,
    ) {
        return Err(errno::Errno::PermissionDenied.as_neg_i32());
    }
    Ok(())
}

/// Check MAY_EXEC on a parent inode: directory modification ops on Linux
/// require search permission on the parent in addition to write permission
/// (may_create/may_delete check MAY_WRITE|MAY_EXEC). Review 5.1 (low):
/// check_parent only checked MAY_WRITE.
fn check_parent_exec_permission(parent_inode: &Inode) -> Result<(), i32> {
    let cred = if let Some(task) = crate::sched::current() {
        task.cred().clone()
    } else {
        crate::process::task::Cred::new_init()
    };
    if !crate::fs::permission::generic_permission(
        parent_inode,
        crate::fs::permission::MAY_EXEC, &cred,
    ) {
        return Err(errno::Errno::PermissionDenied.as_neg_i32());
    }
    Ok(())
}

/// Sticky bit (S_ISVTX) check for deleting/renaming an entry in a sticky
/// directory (review 5.1 high: without this any user with write permission
/// can unlink other users' files in /tmp).
///
/// Mirrors Linux may_delete() → check_sticky(): when the parent directory
/// has the sticky bit, the caller may only remove/rename an entry it owns
/// (entry uid == euid), or the entry's owner is the caller, or the caller
/// holds CAP_FOWNER.
fn check_sticky(parent_inode: &Inode, target_inode: Option<&Inode>) -> Result<(), i32> {
    const S_ISVTX: u32 = 0o1000;
    if parent_inode.mode.bits() & S_ISVTX == 0 {
        return Ok(());
    }

    let cred = if let Some(task) = crate::sched::current() {
        task.cred().clone()
    } else {
        crate::process::task::Cred::new_init()
    };

    if crate::security::has_capability(&cred, crate::security::CAP_FOWNER) {
        return Ok(());
    }

    // Owner of the parent directory may delete anything in it.
    let parent_uid = parent_inode.uid.load(core::sync::atomic::Ordering::Relaxed);
    if cred.euid == parent_uid {
        return Ok(());
    }

    // Otherwise the caller must own the entry itself.
    if let Some(target) = target_inode {
        let target_uid = target.uid.load(core::sync::atomic::Ordering::Relaxed);
        if cred.euid == target_uid {
            return Ok(());
        }
    }

    Err(errno::Errno::PermissionDenied.as_neg_i32())
}

// ============================================================================
// inotify notification helpers (P0-4)
//
// Every VFS change point below calls inotify::notify at its tail so
// registered watches see {IN_CREATE, IN_DELETE, IN_MOVED_FROM/TO,
// IN_MODIFY, IN_ATTRIB, IN_DELETE_SELF, IN_MOVE_SELF} events. Directory
// watches receive the events tagged with the entry name; direct inode
// watches receive them name-less. IN_OPEN/IN_ACCESS/IN_CLOSE_* come from
// the open/read/write/close paths (file.rs / file_open / file_opendir).
// ============================================================================

use crate::fs::inotify::inotify_events as ino;

/// Parent inode of a dentry (for directory-watch name events).
fn dentry_parent_inode(d: &Dentry) -> Option<Arc<Inode>> {
    d.parent.lock().clone().and_then(|p| p.get_inode())
}

/// Notify a change on `inode`, also reaching watches on the parent
/// directory of `dentry` with the entry `name`.
fn notify_about(
    dentry: Option<&Arc<Dentry>>,
    inode: Option<&Inode>,
    mask: u32,
    name: Option<&[u8]>,
    cookie: u32,
) {
    let parent = dentry.and_then(|d| dentry_parent_inode(d));
    crate::fs::inotify::notify(parent.as_deref(), inode, mask, name, cookie);
}

/// Link count of an inode (for IN_DELETE_SELF suppression on hard-linked
/// files: deleting one link does not delete the inode).
fn inode_nlink(inode: &Inode) -> u32 {
    let mut st = crate::fs::Stat::default();
    if inode.op_getattr(&mut st) == 0 {
        st.st_nlink
    } else {
        1
    }
}

/// This helper function is used by operations that need to modify a directory
/// (mkdir, rmdir, unlink, etc.)
fn lookup_parent_dir(pathname: &str) -> Result<(VfsPath, String), i32> {
    let (parent_path, name) = path_parent_and_name(pathname)?;
    // The PARENT's final component is an intermediate component of the
    // operand path — Linux link_path_walk resolves it WITH symlink
    // following (mkdir "symdir/x" creates inside symdir's target). The
    // old lookup_flags::LOOKUP_DIRECTORY argument (0x2) numerically
    // aliased the top-level LOOKUP_NOFOLLOW bit and silently suppressed
    // that follow: creating/renaming through a symlinked directory
    // failed ENOTDIR, and the 42-43-hop ../-chains of LTP rename11 /
    // renameat01 returned ENOTDIR where the reference answers ELOOP
    // (the ELOOP fires one hop later for deeper chains, which is why
    // only that window was wrong).
    let parent_vpath = path_lookup(&parent_path, 0)?;

    // Verify it's a directory
    if let Some(ref inode) = parent_vpath.inode {
        if !inode.mode.is_directory() {
            return Err(errno::Errno::NotADirectory.as_neg_i32());
        }
    }

    Ok((parent_vpath, name))
}

/// F4 route-4 (getdents64 cache): global directory-content epoch.
/// Every SUCCESSFUL directory mutation dispatch below (mkdir, mknod,
/// symlink, rmdir, unlink, link, create via open(O_CREAT), rename,
/// rename_exchange) bumps this counter; a cached getdents64 listing
/// (File::dirent_cache) records the epoch observed when it was
/// materialized and is dropped the moment the epoch moves. One global
/// counter rather than a per-inode epoch: the invalidation story stays
/// airtight (no mutation path can forget to bump a per-inode field it
/// does not know about) at the cost of over-invalidation — a mkdir in
/// one directory also drops unrelated cached listings, which is just a
/// re-scan on a box whose getdents bursts run between mutations.
/// Dynamic filesystems (procfs/devfs/...) never populate the cache, so
/// their un-bumped content changes cannot be served stale.
static VFS_DIR_EPOCH: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Read the directory-content epoch (getdents64 cache key part).
pub fn vfs_dir_epoch() -> u64 {
    VFS_DIR_EPOCH.load(core::sync::atomic::Ordering::Acquire)
}

/// Bump the directory-content epoch — call on EVERY successful
/// directory mutation dispatch (see VFS_DIR_EPOCH above).
fn vfs_dir_epoch_bump() {
    VFS_DIR_EPOCH.fetch_add(1, core::sync::atomic::Ordering::Release);
}


/// Create directory - unified implementation using inode_operations
///
/// This function works across all filesystem types by:
/// 1. Resolving the parent directory path
/// 2. Calling the parent's inode_operations->mkdir
pub fn vfs_mkdir(pathname: &str, mode: u32) -> Result<(), i32> {
    // Serialize the lookup+mutate window (see VFS_MUTATION_LOCK note).
    let _mutation_guard = VFS_MUTATION_LOCK.guard();

    // sc29/sc30 hunt: name the failing stage of a sandbox mkdir. parentdir
    // failures also print the PREFIXED parent path the walk actually used.
    let sbx_mkdir_stage = |st: &str, e: i32| {
        if sbx_want(pathname) && !sbx_noise(pathname) {
            let extra = if st == "parentdir" {
                let (pp, _) = path_parent_and_name(pathname)
                    .unwrap_or((String::from("?"), String::new()));
                format!(" parent='{}'", make_absolute_rooted(&pp))
            } else {
                String::new()
            };
            sbx_trace(
                "mkdir",
                &format!("{} {}", pathname, st),
                &format!("'{}' stage {} -> {}{}", pathname, st, e, extra),
            );
        }
    };

    // EEXIST before any mutation (Linux do_mkdirat; LTP mkdir03) — the
    // old path left the "already exists" decision to the filesystem's
    // mkdir callback, which succeeded.
    //
    // EROFS comes AFTER the existence decision (Linux order:
    // filename_create reports -EEXIST before mnt_want_write can fail
    // -EROFS): mkdir of an EXISTING name inside a read-only bind returns
    // EEXIST, not EROFS — OH's sandbox MakeDirRecursive over the ro
    // /vendor bind treats EEXIST as success (old order aborted the whole
    // bind chain with EROFS).
    match path_lookup(pathname, LOOKUP_NOFOLLOW) {
        Ok(_) => {
            sbx_mkdir_stage("precheck", -17);
            return Err(errno::Errno::FileExists.as_neg_i32());
        }
        // Only a genuinely ABSENT name may be created. Other lookup
        // failures — ELOOP on a symlink ring (LTP mkdir03/rmdir02/
        // mkdirat02 43-hop rings), ENOTDIR, EACCES — propagate to the
        // caller; recomputing the parent below replaced ELOOP with the
        // parent walk's ENOTDIR (observed: 43 hops → ENOTDIR, 44+ →
        // ELOOP). Same rule sys_open already follows.
        Err(e) if e == -(errno::constants::ENOENT) => {}
        Err(e) => {
            sbx_mkdir_stage("precheck", e);
            return Err(e);
        }
    }

    // Write-intent guard (mnt_want_write): new names on a MS_RDONLY mount
    // fail EROFS (LTP needs_rofs family: mkdir03, unlink09, ...).
    check_not_readonly(pathname)?;

    let (parent_vpath, name) = match lookup_parent_dir(pathname) {
        Ok(v) => v,
        Err(e) => {
            sbx_mkdir_stage("parentdir", e);
            return Err(e);
        }
    };

    // Get parent inode
    let parent_inode = parent_vpath.inode.as_ref()
        .ok_or(errno::Errno::NotADirectory.as_neg_i32())?;

    check_parent_write_permission(parent_inode)?;
    check_parent_exec_permission(parent_inode)?;

    // Get inode operations
    let ops = parent_inode.ops.as_ref()
        .ok_or(errno::Errno::ReadOnlyFileSystem.as_neg_i32())?;

    // Call mkdir through inode_operations (INV-VFSOPS-1 dispatcher; the
    // unsupported errno below is the original fn-None branch — EROFS).
    //
    // Linux vfs_prepare_mode for a directory (vfs_mkdir: mask_perms
    // S_IRWXUGO | S_ISVTX, type 0): mode_strip_sgid leaves a directory's
    // mode alone, then mode_strip_umask ANDs out the calling task's umask
    // (no Rux filesystem carries POSIX ACLs, so the strip is never
    // deferred to the filesystem). File creation always took this step
    // (prepare_create_mode); mkdir did not, so `mkdir(p, 0777)` under
    // umask 022 came out 0777 — systemd's /run/user landed world-writable
    // (ub2404).
    // A default access list on the parent narrows the mode in the place
    // of the umask, and a directory takes the list (`acl_create`).
    let umask = match crate::sched::current() {
        Some(task) => task.get_umask(),
        None => 0o022,
    };
    let mut new_mode =
        InodeMode::S_IFDIR | ((mode & 0o7777) & !crate::fs::xattr::umask_for(parent_inode, umask));
    let inherited = match crate::fs::xattr::acl_create(parent_inode, &mut new_mode) {
        Ok(inherited) => inherited,
        Err(e) => {
            let e = e.as_neg_i32();
            sbx_mkdir_stage("fs-mkdir", e);
            return Err(e);
        }
    };
    let inode_mode = InodeMode::new(new_mode);
    let new_inode = match ops.call_mkdir(
        parent_inode.as_ref(),
        name.as_bytes(),
        inode_mode,
        Err(errno::Errno::ReadOnlyFileSystem),
    ) {
        Ok(i) => i,
        Err(e) => {
            let e = e.as_neg_i32();
            sbx_mkdir_stage("fs-mkdir", e);
            return Err(e);
        }
    };
    vfs_dir_epoch_bump();
    parent_inode.dir_mut_gen_bump();

    // inode_init_owner (Linux): a new entry gets the caller's fsuid,
    // and when the PARENT directory has S_ISGID set the child
    // inherits the parent's GID — plus the S_ISGID bit itself for
    // directories. LTP mkdir02 depends on both. Mode AND gid come
    // from the filesystem's getattr: a prior chown of the parent
    // updates the on-disk/fs-private inode while the cached VFS
    // inode keeps its instantiation-time gid, so
    // parent_inode.gid.load() returned a STALE gid and the child
    // inherited the wrong group.
    let (parent_mode_bits, parent_gid) = {
        let mut st = crate::fs::Stat::default();
        if parent_inode.op_getattr(&mut st) == 0 {
            (st.st_mode, st.st_gid as u32)
        } else {
            (
                parent_inode.mode.bits(),
                parent_inode.gid.load(Ordering::Relaxed),
            )
        }
    };
    if parent_mode_bits & 0o2000 != 0 {
        let mut st = crate::fs::Stat::default();
        if new_inode.op_getattr(&mut st) == 0 {
            let keep_uid = st.st_uid as u64;
            let _ = new_inode.op_setattr(
                setattr_attr::ATTR_UID_GID,
                keep_uid,
                parent_gid as u64,
            );
            // Re-read the (possibly updated) mode and set S_ISGID on
            // the new directory, preserving its type bits.
            let mut st2 = crate::fs::Stat::default();
            if new_inode.op_getattr(&mut st2) == 0 {
                let _ = new_inode.op_setattr(
                    setattr_attr::ATTR_MODE,
                    (st2.st_mode | 0o2000) as u64,
                    0,
                );
            }
        }
    }
    crate::fs::xattr::acl_apply(&new_inode, &inherited);

    // Invalidate negative dentry and cache the new one
    if let Some(ref parent_dentry) = parent_vpath.dentry {
        parent_dentry.remove_child(&name);
        let d = Arc::new(Dentry::new(name.clone()));
        d.set_inode(new_inode.clone());
        d.set_parent(parent_dentry.clone());
        parent_dentry.add_child(name.clone(), d);
    }

    // inotify: IN_CREATE|IN_ISDIR on the parent (named).
    crate::fs::inotify::notify(
        Some(parent_inode),
        Some(&new_inode),
        ino::IN_CREATE | ino::IN_ISDIR,
        Some(name.as_bytes()),
        0,
    );

    Ok(())
}

/// Create a special node (device / FIFO / socket) on the filesystem that
/// OWNS the parent directory — Linux do_mknodat + vfs_mknod parity (OH
/// Phase 1b: OH's init mounts its own tmpfs over /dev and mknods
/// /dev/{null,random,urandom,kmsg}; the node must land on that tmpfs, not
/// in the devfs tree the string prefix alone would suggest).
///
/// `mode` carries the S_IFMT type bits plus permissions; `dev` is the
/// USERSPACE dev_t exactly as the syscall received it (new_encode_dev
/// layout — the filesystem stores it verbatim so stat() reports what
/// userspace makedev(3) built).
///
/// Filesystems without an mknod inode op report EOPNOTSUPP so the caller
/// can fall back to legacy paths (devfs's registry-internal mknod).
/// umask is applied by the caller (sys_mknodat), matching
/// do_mknodat's `mode &= ~current_umask()`.
pub fn vfs_mknod(pathname: &str, mode: u32, dev: u64) -> Result<(), i32> {
    // Serialize the lookup+mutate window (see VFS_MUTATION_LOCK note).
    let _mutation_guard = VFS_MUTATION_LOCK.guard();

    // EEXIST before any mutation (do_mknodat resolves through
    // user_path_create, which fails on an existing name). EROFS after
    // the existence decision — same order as vfs_mkdir.
    match path_lookup(pathname, LOOKUP_NOFOLLOW) {
        Ok(_) => return Err(errno::Errno::FileExists.as_neg_i32()),
        Err(e) if e == -(errno::constants::ENOENT) => {}
        Err(e) => return Err(e),
    }

    // Write-intent guard after the existence decision (see vfs_mkdir).
    check_not_readonly(pathname)?;

    let (parent_vpath, name) = lookup_parent_dir(pathname)?;
    let parent_inode = parent_vpath.inode.as_ref()
        .ok_or(errno::Errno::NotADirectory.as_neg_i32())?;

    check_parent_write_permission(parent_inode)?;
    check_parent_exec_permission(parent_inode)?;

    let ops = parent_inode.ops.as_ref()
        .ok_or(-(errno::constants::EOPNOTSUPP))?;

    // INV-VFSOPS-1 dispatcher; unsupported errno is EOPNOTSUPP (the
    // original fn-None branch — callers fall back to legacy paths).
    // A default access list on the parent narrows the mode in the place
    // of the umask, and the new inode takes the list (`acl_create`).
    let mut create_mode = mode & 0o170000 | (mode & 0o7777);
    let inherited =
        crate::fs::xattr::acl_create(parent_inode, &mut create_mode).map_err(|e| e.as_neg_i32())?;
    {
        let inode_mode = crate::fs::inode::InodeMode::new(create_mode);
        ops.call_mknod(
            parent_inode.as_ref(),
            name.as_bytes(),
            inode_mode,
            dev,
            Err(errno::Errno::OperationNotSupported),
        )
        .map_err(|e| e.as_neg_i32())?;
    }
    vfs_dir_epoch_bump();
    parent_inode.dir_mut_gen_bump();

    // Invalidate any stale (negative) dentry, the same
    // discipline as vfs_mkdir. The mknod callback returns no
    // inode here, so the next lookup repopulates it lazily.
    if let Some(ref parent_dentry) = parent_vpath.dentry {
        parent_dentry.remove_child(&name);
    }
    // The inode the callback made is not in hand: the node is looked up
    // to be given what its directory handed it.
    if !inherited.is_empty() {
        if let Ok(made) = path_lookup(pathname, LOOKUP_NOFOLLOW) {
            if let Some(inode) = &made.inode {
                crate::fs::xattr::acl_apply(inode, &inherited);
            }
        }
    }

    // inotify: IN_CREATE (named) on the parent.
    crate::fs::inotify::notify(
        Some(parent_inode),
        None,
        ino::IN_CREATE,
        Some(name.as_bytes()),
        0,
    );

    Ok(())
}

/// Create symbolic link - unified implementation using inode_operations
pub fn vfs_symlink(pathname: &str, target: &str) -> Result<(), i32> {
    // Serialize the lookup+mutate window (see VFS_MUTATION_LOCK note).
    let _mutation_guard = VFS_MUTATION_LOCK.guard();

    // EEXIST before any mutation (Linux sys_symlinkat; LTP symlink01
    // derivatives expect failure when the link name is taken). EROFS
    // after the existence decision — same order as vfs_mkdir.
    if path_lookup(pathname, LOOKUP_NOFOLLOW).is_ok() {
        return Err(errno::Errno::FileExists.as_neg_i32());
    }

    check_not_readonly(pathname)?;

    let (parent_vpath, name) = lookup_parent_dir(pathname)?;

    let parent_inode = parent_vpath.inode.as_ref()
        .ok_or(errno::Errno::NotADirectory.as_neg_i32())?;

    check_parent_write_permission(parent_inode)?;
    check_parent_exec_permission(parent_inode)?;

    let ops = parent_inode.ops.as_ref()
        .ok_or(errno::Errno::ReadOnlyFileSystem.as_neg_i32())?;

    // INV-VFSOPS-1 dispatcher; unsupported errno is EROFS (the original
    // fn-None branch).
    {
        let new_inode = ops
            .call_symlink(
                parent_inode.as_ref(),
                name.as_bytes(),
                target.as_bytes(),
                Err(errno::Errno::ReadOnlyFileSystem),
            )
            .map_err(|e| e.as_neg_i32())?;
        vfs_dir_epoch_bump();
        parent_inode.dir_mut_gen_bump();

        // Invalidate negative dentry and cache the new one
        if let Some(ref parent_dentry) = parent_vpath.dentry {
            parent_dentry.remove_child(&name);
            let d = Arc::new(Dentry::new(name.clone()));
            d.set_inode(new_inode);
            d.set_parent(parent_dentry.clone());
            parent_dentry.add_child(name.clone(), d);
        }

        // inotify: IN_CREATE on the parent (named).
        crate::fs::inotify::notify(
            Some(parent_inode),
            None,
            ino::IN_CREATE,
            Some(name.as_bytes()),
            0,
        );

        Ok(())
    }
}

/// Remove directory - unified implementation using inode_operations
pub fn vfs_rmdir(pathname: &str) -> Result<(), i32> {
    // Linux do_rmdir: "." (or "..") as the final component is EINVAL,
    // not an attempt to remove the parent directory itself (LTP
    // rmdir02's EINVAL case used to surface as ENOTEMPTY from the
    // resolved cwd). The test runs on the RAW path — normalization
    // strips "." components, so it is checked before normalizing. It
    // also precedes every filesystem-touching check (do_rmdir rejects
    // LAST_DOT before any lookup: rmdir(".") on a read-only filesystem
    // is EINVAL, not EROFS).
    {
        let last = pathname.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if last == "." || last == ".." {
            return Err(errno::Errno::InvalidArgument.as_neg_i32());
        }
    }

    // Linux may_delete(): a dentry that is a mountpoint answers EBUSY —
    // and this BEATS the read-only check of the mounted filesystem (the
    // victim's mount is what is busy; the parent decides writability).
    // LTP rmdir02's EBUSY case runs on the framework's READ-ONLY tmpfs
    // mntpoint: the entry check_not_readonly below saw the RO mount
    // first and answered EROFS. Gated on the target being on a
    // read-only mount — the only case where the RO check would preempt
    // EBUSY — so read-write workloads (pbench mkdir/rmdir churn) pay no
    // extra parent walk. Probe-only-if-positive: every other resolution
    // outcome (missing parent, non-directory mid-path, ...) falls
    // through to the regular path below, whose error precedence (ENOENT
    // / ENOTDIR / ELOOP) is unchanged.
    if path_on_readonly_mount(pathname) {
        if let Ok((parent_vpath, name)) = lookup_parent_dir(pathname) {
            if let Some(ref parent_dentry) = parent_vpath.dentry {
                if let Some(child) = parent_dentry.lookup_child(&name) {
                    if child.get_mount().is_some() {
                        return Err(errno::Errno::DeviceOrResourceBusy.as_neg_i32());
                    }
                }
            }
        }
    }

    check_not_readonly(pathname)?;

    // Serialize the lookup+mutate window (see VFS_MUTATION_LOCK note).
    let _mutation_guard = VFS_MUTATION_LOCK.guard();

    // Look up the target inode to get its ino for cache invalidation
    // (and its owner for the sticky-bit check). Walk errors other than
    // the final component's ENOENT propagate (Linux
    // filename_parent_directory): ENOTDIR for a non-directory mid-path
    // (rmdir "file/x") and ELOOP on symlink rings — the old `.ok()`
    // swallow let both fall through to the parent resolution and
    // resurface as ENOENT.
    let target_vpath = match path_lookup(pathname, 0) {
        Ok(vp) => Some(vp),
        Err(e) if e == -(errno::constants::ENOENT) => None,
        Err(e) => return Err(e),
    };
    let target_ino_and_fs_id = target_vpath.as_ref().and_then(|vp| {
        vp.inode.as_ref().map(|i| (i.ino, i.fs_id))
    });

    // chattr gate (Linux may_delete): IMMUTABLE and APPEND-only entries
    // cannot be removed — EPERM, regardless of ownership. The flags come
    // from FS_IOC_SETFLAGS (ext4 persists them in the on-disk i_flags).
    if let Some(flags) = target_vpath.as_ref().and_then(|vp| {
        vp.inode.as_ref().map(|i| {
            i.ioc_flags.load(core::sync::atomic::Ordering::Acquire)
        })
    }) {
        if flags
            & (crate::fs::inode::FS_IMMUTABLE_FL | crate::fs::inode::FS_APPEND_FL)
            != 0
        {
            return Err(errno::Errno::OperationNotPermitted.as_neg_i32());
        }
    }

    let (parent_vpath, name) = lookup_parent_dir(pathname)?;

    // Get parent inode
    let parent_inode = parent_vpath.inode.as_ref()
        .ok_or(errno::Errno::NotADirectory.as_neg_i32())?;

    check_parent_write_permission(parent_inode)?;
    check_parent_exec_permission(parent_inode)?;

    // Sticky bit: rmdir of another user's entry in a +t directory.
    check_sticky(
        parent_inode,
        target_vpath.as_ref().and_then(|vp| vp.inode.as_ref().map(|a| a.as_ref())),
    )?;

    // A mount point cannot be rmdir'd — EBUSY (Linux may_delete sees the
    // dentry's live mount; LTP rmdir02's MNT_POINT case). Removing the
    // covered dentry under a live mount would strand it.
    if let Some(ref parent_dentry) = parent_vpath.dentry {
        if let Some(child) = parent_dentry.lookup_child(&name) {
            if child.get_mount().is_some() {
                return Err(errno::Errno::DeviceOrResourceBusy.as_neg_i32());
            }
        }
    }

    // Get inode operations
    let ops = parent_inode.ops.as_ref()
        .ok_or(errno::Errno::ReadOnlyFileSystem.as_neg_i32())?;

    // Call rmdir through inode_operations (INV-VFSOPS-1 dispatcher;
    // unsupported errno is EROFS, the original fn-None branch).
    let result = ops.call_rmdir(
        parent_inode.as_ref(),
        name.as_bytes(),
        errno::Errno::ReadOnlyFileSystem.as_neg_i32(),
    );
    if result == 0 {
        vfs_dir_epoch_bump();
        parent_inode.dir_mut_gen_bump();
        // Invalidate icache entry for the removed directory
        if let Some((ino, fs_id)) = target_ino_and_fs_id {
            crate::fs::inode::icache_remove(ino, fs_id);
        }
        // Kill the cached dentry the same way unlink does: negative
        // flag for fds still holding an Arc (getdents02), inode
        // dropped, entry detached from the parent's child map —
        // cached-forever negative dentries are an unbounded heap
        // leak under mkdir/rmdir churn.
        if let Some(ref parent_dentry) = parent_vpath.dentry {
            if let Some(child) = parent_dentry.lookup_child(&name) {
                child.set_negative();
                child.clear_inode();
                parent_dentry.remove_child(&name);
            }
        }
        // inotify: IN_DELETE|IN_ISDIR on the parent (named) and
        // IN_DELETE_SELF on the directory itself (auto-removes its
        // watches, delivering IN_IGNORED).
        let target_inode = target_vpath.as_ref().and_then(|vp| vp.inode.clone());
        crate::fs::inotify::notify(
            Some(parent_inode),
            None,
            ino::IN_DELETE | ino::IN_ISDIR,
            Some(name.as_bytes()),
            0,
        );
        if let Some(ref ti) = target_inode {
            // IN_ISDIR is NOT set on IN_DELETE_SELF (Linux
            // fsnotify_nameremove / inotify(7): the flag belongs
            // to the parent's named IN_DELETE above).
            crate::fs::inotify::notify(
                None,
                Some(ti),
                ino::IN_DELETE_SELF,
                None,
                0,
            );
        }
        Ok(())
    } else {
        Err(result)
    }
}

/// Unlink file - unified implementation using inode_operations
pub fn vfs_unlink(pathname: &str) -> Result<(), i32> {
    check_not_readonly(pathname)?;

    // POSIX/Linux: an empty pathname is ENOENT (name resolution fails
    // before anything else; resolving "" must never fall back to the
    // current/root directory) — LTP unlink07.
    if pathname.is_empty() {
        return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
    }

    // Serialize the lookup+mutate window (see VFS_MUTATION_LOCK note).
    let _mutation_guard = VFS_MUTATION_LOCK.guard();

    // Look up the target inode to get its ino for cache invalidation
    // (and its owner for the sticky-bit check).
    let target_vpath = path_lookup(pathname, 0).ok();
    let target_ino_and_fs_id = target_vpath.as_ref().and_then(|vp| {
        vp.inode.as_ref().map(|i| (i.ino, i.fs_id))
    });

    // chattr gate (Linux may_delete): IMMUTABLE and APPEND-only entries
    // cannot be removed — EPERM, regardless of ownership. The flags come
    // from FS_IOC_SETFLAGS (ext4 persists them in the on-disk i_flags).
    if let Some(flags) = target_vpath.as_ref().and_then(|vp| {
        vp.inode.as_ref().map(|i| {
            i.ioc_flags.load(core::sync::atomic::Ordering::Acquire)
        })
    }) {
        if flags
            & (crate::fs::inode::FS_IMMUTABLE_FL | crate::fs::inode::FS_APPEND_FL)
            != 0
        {
            return Err(errno::Errno::OperationNotPermitted.as_neg_i32());
        }
    }

    let (parent_vpath, name) = lookup_parent_dir(pathname)?;

    // Get parent inode
    let parent_inode = parent_vpath.inode.as_ref()
        .ok_or(errno::Errno::NotADirectory.as_neg_i32())?;

    check_parent_write_permission(parent_inode)?;
    check_parent_exec_permission(parent_inode)?;

    // Sticky bit: unlink of another user's entry in a +t directory
    // (e.g. /tmp) must fail with EACCES (review 5.1 high).
    check_sticky(
        parent_inode,
        target_vpath.as_ref().and_then(|vp| vp.inode.as_ref().map(|a| a.as_ref())),
    )?;

    // Get inode operations
    let ops = parent_inode.ops.as_ref()
        .ok_or(errno::Errno::ReadOnlyFileSystem.as_neg_i32())?;

    // Call unlink through inode_operations (INV-VFSOPS-1 dispatcher;
    // unsupported errno is EROFS, the original fn-None branch).
    // Room on the deferred-deletion queue before anything changes on
    // disk. An inode whose last link goes away is queued by its
    // destructor, wherever the last reference lets go (the dentry
    // reclaim pass included), which must not allocate there.
    crate::fs::ext4::reap_queue_reserve();
    let result = ops.call_unlink(
        parent_inode.as_ref(),
        name.as_bytes(),
        errno::Errno::ReadOnlyFileSystem.as_neg_i32(),
    );
    if result == 0 {
        vfs_dir_epoch_bump();
        parent_inode.dir_mut_gen_bump();
        // inotify: capture the target inode before the caches drop
        // it — IN_DELETE on the parent (named); IN_DELETE_SELF on
        // the inode itself only when the last link went away.
        let target_inode = target_vpath.as_ref().and_then(|vp| vp.inode.clone());
        // The in-memory link count follows the disk one; the count on
        // the disk after the unlink decides. The other filesystems (and
        // a disk that could not be read) still report the pre-unlink
        // count, where the last link made it 1.
        let disk_nlink = target_inode
            .as_ref()
            .and_then(|ti| crate::fs::ext4::link_count_dropped(ti));
        let last_link = match (target_inode.as_ref(), disk_nlink) {
            (_, Some(n)) => n == 0,
            (Some(i), None) => inode_nlink(i) <= 1,
            (None, _) => true,
        };
        if last_link {
            // The inode is being deleted: its destructor queues the
            // freeing of its number and blocks (ext4_destroy_inode).
            if let Some(ti) = target_inode.as_ref() {
                ti.mark_dying();
            }
        }

        // Invalidate icache entry for the removed inode
        if let Some((ino, fs_id)) = target_ino_and_fs_id {
            crate::fs::inode::icache_remove(ino, fs_id);
        }
        // P1 FIFO: drop the named-pipe peer registered for this
        // inode — the path is going away, and a future mknod of
        // the same name allocates a NEW inode (fresh pipe). Fds
        // that still hold the old pipe keep it alive via their
        // private_data Arc (POSIX unlinked-FIFO semantics).
        if let Some(ref vp) = target_vpath {
            if let Some(ref i) = vp.inode {
                if i.mode.is_fifo() {
                    crate::fs::fifo::forget(i.fs_id, i.ino);
                }
            }
        }
        // Kill the cached dentry: mark it negative first (fds that
        // still hold their own Arc must observe the deletion —
        // getdents02's unlinked-directory readdir), clear its inode,
        // then DETACH it from the parent's child map. Keeping the
        // negative entry cached forever leaked one Dentry + name
        // String per deleted file (no dcache reclaim exists), which
        // exhausted the 128MB kernel heap under creat/unlink churn
        // (LTP inode02: ALLOCTHROW storm ~40s into the run).
        if let Some(ref parent_dentry) = parent_vpath.dentry {
            if let Some(child) = parent_dentry.lookup_child(&name) {
                child.set_negative();
                child.clear_inode();
                parent_dentry.remove_child(&name);
            }
        }

        // IN_DELETE goes to the parent watch (named); the inode
        // itself first gets IN_ATTRIB — unlink(2) drops its link
        // count, and that metadata change is reported to the
        // file's own watch (LTP inotify04: an unlinked watched
        // file must see IN_ATTRIB before IN_DELETE_SELF) — then
        // IN_DELETE_SELF when the last link went away.
        crate::fs::inotify::notify(
            Some(parent_inode),
            None,
            ino::IN_DELETE,
            Some(name.as_bytes()),
            0,
        );
        if let Some(ref ti) = target_inode {
            crate::fs::inotify::notify(None, Some(ti), ino::IN_ATTRIB, None, 0);
        }
        if last_link {
            if let Some(ref ti) = target_inode {
                crate::fs::inotify::notify(
                    None,
                    Some(ti),
                    ino::IN_DELETE_SELF,
                    None,
                    0,
                );
            }
        }
        Ok(())
    } else {
        Err(result)
    }
}

/// Create hard link - unified implementation using inode_operations
pub fn vfs_link(oldpath: &str, newpath: &str) -> Result<(), i32> {
    // Serialize the lookup+mutate window (see VFS_MUTATION_LOCK note).
    let _mutation_guard = VFS_MUTATION_LOCK.guard();

    // EROFS when the DESTINATION would be created on a read-only mount.
    check_not_readonly(newpath)?;

    // Lookup the source file
    let src_vpath = path_lookup(oldpath, 0)?;
    let src_inode = src_vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    // Linux may_linkat: hard-linking a DIRECTORY is EPERM (directory link
    // counts are maintained by mkdir/rmdir only). LTP link08/linkat01
    // expect EPERM, previously the filesystem callback surfaced EISDIR.
    if src_inode.mode.is_directory() {
        return Err(errno::Errno::OperationNotPermitted.as_neg_i32());
    }

    // Lookup parent directory of new path
    let (parent_vpath, name) = lookup_parent_dir(newpath)?;
    let parent_inode = parent_vpath.inode.as_ref()
        .ok_or(errno::Errno::NotADirectory.as_neg_i32())?;

    // Cross-device link is not allowed: source and destination must live on
    // the same filesystem (compare inode ops tables). Without this, the
    // parent's link callback would type-confuse a foreign inode.
    if !core::ptr::eq(
        src_inode.ops.as_ref().map(|o| *o as *const _).unwrap_or(core::ptr::null()),
        parent_inode.ops.as_ref().map(|o| *o as *const _).unwrap_or(core::ptr::null()),
    ) {
        return Err(errno::Errno::CrossDeviceLink.as_neg_i32());
    }

    check_parent_write_permission(parent_inode)?;
    check_parent_exec_permission(parent_inode)?;

    // Get inode operations
    let ops = parent_inode.ops.as_ref()
        .ok_or(errno::Errno::ReadOnlyFileSystem.as_neg_i32())?;

    // Call link through inode_operations (INV-VFSOPS-1 dispatcher;
    // unsupported errno is EROFS, the original fn-None branch).
    let result = ops.call_link(
        parent_inode.as_ref(),
        name.as_bytes(),
        src_inode.as_ref(),
        errno::Errno::ReadOnlyFileSystem.as_neg_i32(),
    );
    if result == 0 {
        vfs_dir_epoch_bump();
        parent_inode.dir_mut_gen_bump();
        // Invalidate stale/negative dentry at new path
        if let Some(ref parent_dentry) = parent_vpath.dentry {
            parent_dentry.remove_child(&name);
        }
        // inotify: a hard link appearing is IN_CREATE in the
        // destination directory (named); the linked inode itself
        // sees IN_ATTRIB (its link count changed).
        crate::fs::inotify::notify(
            Some(parent_inode),
            None,
            ino::IN_CREATE,
            Some(name.as_bytes()),
            0,
        );
        crate::fs::inotify::notify(None, Some(src_inode), ino::IN_ATTRIB, None, 0);
        Ok(())
    } else {
        Err(result)
    }
}

/// Rename file/directory
pub fn vfs_rename(oldpath: &str, newpath: &str) -> Result<(), i32> {
    // Serialize the lookup+mutate window (see VFS_MUTATION_LOCK note):
    // both the source and destination sequences must be atomic against a
    // concurrent creator/unlinker.
    let _mutation_guard = VFS_MUTATION_LOCK.guard();
    // EROFS when either end lives on a read-only mount (Linux mnt_want_write
    // on both the source and destination parents).
    check_not_readonly(oldpath)?;
    check_not_readonly(newpath)?;
    vfs_rename_locked(oldpath, newpath)
}

/// Lock-free rename core — caller must hold VFS_MUTATION_LOCK (either
/// directly via vfs_rename, or across a multi-step sequence such as
/// vfs_rename_exchange that must not interleave with other mutations).
fn vfs_rename_locked(oldpath: &str, newpath: &str) -> Result<(), i32> {
    // Lookup parent directories of both paths
    let (old_parent_vpath, old_name) = lookup_parent_dir(oldpath)?;
    let (new_parent_vpath, new_name) = lookup_parent_dir(newpath)?;

    let old_parent = old_parent_vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    let new_parent = new_parent_vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    // Rename across filesystems is not allowed: both parents must share the
    // same inode ops table, otherwise the rename callback would type-confuse
    // a foreign parent inode (e.g. rootfs_rename on a procfs inode).
    if !core::ptr::eq(
        old_parent.ops.as_ref().map(|o| *o as *const _).unwrap_or(core::ptr::null()),
        new_parent.ops.as_ref().map(|o| *o as *const _).unwrap_or(core::ptr::null()),
    ) {
        return Err(errno::Errno::CrossDeviceLink.as_neg_i32());
    }

    check_parent_write_permission(old_parent)?;
    check_parent_exec_permission(old_parent)?;
    check_parent_write_permission(new_parent)?;
    check_parent_exec_permission(new_parent)?;

    // Sticky-bit checks on BOTH parents: renaming out of a sticky dir
    // requires owning the source entry; renaming into a sticky dir
    // requires owning the replaced entry (if any) — mirrors Linux
    // may_delete() on both ends (review 5.1 high).
    let source_vpath = path_lookup(oldpath, 0).ok();
    // The source must exist (ENOENT) — checked before any no-op logic so
    // rename(missing, x) reports ENOENT (rename13's control case).
    let src_inode = source_vpath
        .as_ref()
        .and_then(|vp| vp.inode.as_ref())
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?
        .clone();
    check_sticky(old_parent, Some(src_inode.as_ref()))?;
    let replaced_vpath = path_lookup(newpath, 0).ok();
    let replaced_inode = replaced_vpath
        .as_ref()
        .and_then(|vp| vp.inode.as_ref())
        .map(|a| a.clone());
    if replaced_vpath.is_some() {
        check_sticky(
            new_parent,
            replaced_vpath.as_ref().and_then(|vp| vp.inode.as_ref()).map(|a| a.as_ref()),
        )?;
    }

    // Final-component length: a destination name over NAME_MAX would be
    // uncreatable (rename10: a 256-char single component must fail
    // ENAMETOOLONG even when the total path is short).
    const NAME_MAX: usize = 255;
    if new_name.len() > NAME_MAX || old_name.len() > NAME_MAX {
        return Err(-(errno::constants::ENAMETOOLONG));
    }

    // Renaming onto the same entry (identical path or hard link) is a
    // successful no-op (rename(2): "If oldpath and newpath are ... hard
    // links referring to the same file, rename() does nothing and returns
    // success" — rename13).
    if let Some(ref ri) = replaced_inode {
        if Arc::ptr_eq(&ri, &src_inode) {
            return Ok(());
        }
    }

    // Type clash (may_delete/may_create parity): a non-directory cannot
    // replace an existing directory (EISDIR — rename05), and a directory
    // cannot replace an existing non-directory (ENOTDIR — rename07).
    if let Some(ref ri) = replaced_inode {
        let src_is_dir = src_inode.mode.is_directory();
        let dst_is_dir = ri.mode.is_directory();
        if !src_is_dir && dst_is_dir {
            return Err(errno::Errno::IsADirectory.as_neg_i32());
        }
        if src_is_dir && !dst_is_dir {
            return Err(errno::Errno::NotADirectory.as_neg_i32());
        }
    }


    // Rename a directory into itself or its own subdirectory would create a
    // ".." cycle — check the ancestor chain of the new parent (review 5.5:
    // rename 环检查错). Only directories can form cycles.
    if let Some(ref src_inode) = source_vpath.as_ref().and_then(|vp| vp.inode.as_ref()) {
        if src_inode.mode.is_directory() {
            // Renaming a dir to the same place is a no-op.
            if let (Some(ref old_d), Some(ref new_d)) = (&old_parent_vpath.dentry, &new_parent_vpath.dentry) {
                if Arc::ptr_eq(old_d, new_d) && old_name == new_name {
                    return Ok(());
                }
            }
            let new_parent_ino = new_parent.ino;
            if new_parent_ino == src_inode.ino
                || is_ancestor_of(Arc::clone(new_parent), src_inode.ino)
            {
                return Err(errno::Errno::InvalidArgument.as_neg_i32());
            }
        }
    }

    // Use old_parent's inode ops for rename
    let result = old_parent.op_rename(old_name.as_bytes(), new_parent, new_name.as_bytes());
    if result == 0 {
        vfs_dir_epoch_bump();
        // Negative-memo invalidation: the name left old_parent (its
        // still-missing verdict stays TRUE but is re-proven by the gen
        // bump) and arrived in new_parent (any memo there was wrong the
        // moment the name appeared).
        old_parent.dir_mut_gen_bump();
        new_parent.dir_mut_gen_bump();
        // Keep the dentry cache in step with the on-disk rename by MOVING
        // the renamed entry's cached dentry (reference d_move): the dentry
        // — with its whole cached subtree — is re-attached under the new
        // parent/name. The old invalidate-both code dropped it, which left
        // detached-but-still-linked chains behind: any task holding a
        // dentry reference INTO the renamed subtree (cwd/root recorded as
        // a dentry) kept building the OLD path from the stale chain, so
        // every relative lookup under that prefix failed with ENOENT (LTP
        // inotify02 renames its own working directory; the following
        // relative unlink() broke).
        if let Some(ref new_pd) = new_parent_vpath.dentry {
            // The replaced entry (if any) was deleted by the rename:
            // invalidate its cached dentry so the moved one can take the
            // name slot.
            if let Some(replaced) = new_pd.lookup_child(&new_name) {
                replaced.set_negative();
                replaced.clear_inode();
                new_pd.remove_child(&new_name);
            }
        }
        if let Some(ref old_pd) = old_parent_vpath.dentry {
            if let Some(child) = old_pd.lookup_child(&old_name) {
                old_pd.remove_child(&old_name);
                *child.name.lock() = new_name.clone();
                if let Some(ref new_pd) = new_parent_vpath.dentry {
                    child.set_parent(new_pd.clone());
                    new_pd.add_child(new_name.clone(), child);
                } else {
                    // New parent has no cached dentry to hang the moved
                    // subtree from — fall back to plain invalidation (the
                    // entry is reachable again through a fresh lookup).
                    child.set_negative();
                    child.clear_inode();
                }
            }
        }

        // inotify: IN_MOVED_FROM on the old parent and IN_MOVED_TO on the
        // new parent share a nonzero cookie so watchers can correlate the
        // halves; the inode itself gets IN_MOVE_SELF.
        let src_inode = source_vpath.as_ref().and_then(|vp| vp.inode.clone());
        let isdir = src_inode
            .as_ref()
            .map(|i| i.mode.is_directory())
            .unwrap_or(false);
        let dir_bit = if isdir { ino::IN_ISDIR } else { 0 };
        let cookie = crate::fs::inotify::alloc_cookie();
        // MOVED_FROM/MOVED_TO go to parent-directory watches (named); a
        // direct watch on the file sees only IN_MOVE_SELF below.
        crate::fs::inotify::notify(
            Some(old_parent),
            None,
            ino::IN_MOVED_FROM | dir_bit,
            Some(old_name.as_bytes()),
            cookie,
        );
        crate::fs::inotify::notify(
            Some(new_parent),
            None,
            ino::IN_MOVED_TO | dir_bit,
            Some(new_name.as_bytes()),
            cookie,
        );
        if let Some(ref si) = src_inode {
            // IN_ISDIR is NOT set on IN_MOVE_SELF (Linux fsnotify_move
            // tags only the parent's named MOVED_FROM/MOVED_TO records).
            crate::fs::inotify::notify(
                None,
                Some(si),
                ino::IN_MOVE_SELF,
                None,
                0,
            );
        }
        Ok(())
    } else {
        Err(result)
    }
}

/// Walk the ".." chain of `dir` and report whether `candidate_ino` is an
/// ancestor of `dir` (bounded to 64 hops to survive corrupt trees).
fn is_ancestor_of(start: Arc<Inode>, candidate_ino: u64) -> bool {
    let mut current = start;
    let mut guard_count = 0;
    while guard_count < 64 {
        guard_count += 1;
        // Read ".." through the filesystem's lookup op.
        match current.op_lookup(b"..") {
            Ok(parent_ino) => {
                if parent_ino == candidate_ino {
                    return true;
                }
                if parent_ino == current.ino {
                    return false; // reached filesystem root
                }
                // Materialize the parent inode through iget
                // (INV-VFSOPS-1 dispatcher; unsupported → give up).
                let ops = match current.ops {
                    Some(o) => o,
                    None => return false,
                };
                let parent_inode = match ops.call_iget(
                    &current,
                    b"..",
                    parent_ino,
                    Err(errno::Errno::NoSuchFileOrDirectory),
                ) {
                    Ok(i) => i,
                    Err(_) => return false,
                };
                current = parent_inode;
            }
            Err(_) => return false,
        }
    }
    false
}

/// renameat2(RENAME_EXCHANGE): atomically swap the two paths.
///
/// Both paths must exist (ENOENT otherwise). The swap runs under one
/// VFS_MUTATION_LOCK hold as a three-rename ballet through a unique
/// hidden temp name in the NEW path's parent directory:
///   A → tmp, B → A, tmp → B
/// The whole sequence is serialized against every other VFS mutation
/// (create/unlink/rename take the same lock), so no concurrent mutation
/// can interleave. Concurrent READS can observe the intermediate
/// A-missing window — a full directory-entry-level swap would need
/// per-filesystem support; documented approximation, final state and
/// crash-window-mates are correct.
pub fn vfs_rename_exchange(oldpath: &str, newpath: &str) -> Result<(), i32> {
    use alloc::format;
    use alloc::string::ToString;

    if oldpath == newpath {
        // Exchanging a path with itself is a no-op (Linux returns 0).
        // But it must still exist.
        let mut st = crate::fs::Stat::new();
        return stat_file_by_path(oldpath, &mut st);
    }

    let _mutation_guard = VFS_MUTATION_LOCK.guard();

    // Both endpoints must exist.
    let old_vpath = path_lookup(oldpath, 0)
        .map_err(|_| errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    let new_vpath = path_lookup(newpath, 0)
        .map_err(|_| errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    // A directory swap across an ancestor relationship would create a
    // ".." cycle — reject like plain rename does.
    if let (Some(ref oi), Some(ref ni)) = (&old_vpath.inode, &new_vpath.inode) {
        if oi.mode.is_directory() || ni.mode.is_directory() {
            if is_ancestor_of(Arc::clone(oi), ni.ino) || is_ancestor_of(Arc::clone(ni), oi.ino) {
                return Err(errno::Errno::InvalidArgument.as_neg_i32());
            }
        }
    }

    // Unique hidden temp name in the new path's parent directory (same
    // filesystem as B by construction, so the renames cannot hit EXDEV).
    static EXCHANGE_COUNTER: core::sync::atomic::AtomicU64 =
        core::sync::atomic::AtomicU64::new(0);
    let n = EXCHANGE_COUNTER.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let tmp_name = format!(
        ".rux-rex-{:x}-{:x}",
        crate::drivers::timer::get_jiffies(),
        n
    );
    let new_parent_str = match newpath.rfind('/') {
        Some(0) => "/".to_string(),
        Some(idx) => newpath[..idx].to_string(),
        None => ".".to_string(),
    };
    let tmp_path = format!("{}/{}", new_parent_str.trim_end_matches('/'), tmp_name);

    // A → tmp (B's directory), B → A, tmp → B.
    vfs_rename_locked(oldpath, &tmp_path)?;
    if let Err(e) = vfs_rename_locked(newpath, oldpath) {
        // Roll back: tmp → A restores the original state.
        let _ = vfs_rename_locked(&tmp_path, oldpath);
        return Err(e);
    }
    if let Err(e) = vfs_rename_locked(&tmp_path, newpath) {
        // B already sits at A's name; restore by moving it back and
        // unwinding the first rename.
        let _ = vfs_rename_locked(oldpath, newpath);
        let _ = vfs_rename_locked(&tmp_path, oldpath);
        return Err(e);
    }
    Ok(())
}
///
/// # Arguments
/// - `pathname`: file path
/// - `mode`: new permission bits (e.g., 0o644)
pub fn vfs_chmod(pathname: &str, mode: u32) -> Result<(), i32> {
    check_not_readonly(pathname)?;

    let vpath = path_lookup(pathname, 0)?;
    let inode = vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    // Linux chmod_common → notify_change → setattr_prepare (fs/attr.c):
    // "Make sure a caller can chmod" is inode_owner_or_capable()
    // (fs/inode.c) — the caller's fsuid IS the inode owner, or the caller
    // holds CAP_FOWNER. There is no uid-0 arm: root passes because it
    // carries the capability.
    //
    // The old rule (euid == 0 || euid == owner) had no capability arm.
    // A service running as a dedicated user with CAP_CHOWN + CAP_FOWNER —
    // OH's ueventd (uid ueventd; caps DAC_OVERRIDE MKNOD CHOWN FOWNER
    // SETGID) — creates a node it owns, chowns it to root (CAP_CHOWN,
    // accepted by vfs_chown), is then no longer the owner, and every
    // chmod on its nodes failed EPERM: 37 nodes per boot including
    // /dev/dri/card0 and /dev/dri/renderD128 (ueventd.config: 0666 0
    // 1003), which stayed owner-only so render_service could not open the
    // GPU (black screen, 2026-12-02). The reference kernel runs the same
    // ueventd with zero such warnings.
    let cred = if let Some(task) = crate::sched::current() {
        task.cred().clone()
    } else {
        crate::process::task::Cred::new_init()
    };
    let inode_uid = inode.uid.load(Ordering::Relaxed);
    if cred.fsuid != inode_uid
        && !crate::security::has_capability(&cred, crate::security::CAP_FOWNER)
    {
        return Err(errno::Errno::OperationNotPermitted.as_neg_i32());
    }

    // Linux chmod_common/notify_change: only the permission + special bits
    // (S_IALLUGO = 0o7777) are honored — type bits in the request are
    // ignored, not rejected (LTP chmod05 passes S_IFDIR|mode).
    let mode = mode & 0o7777;
    // notify_change "Also check the setgid bit!" — in_group_or_capable():
    // a caller that is not in the file's group (fsgid or supplementary)
    // and does not hold CAP_FSETID loses S_ISGID on chmod (setgid dirs /
    // executables must not survive a downgrade by a non-member).
    let inode_gid = inode.gid.load(Ordering::Relaxed);
    let in_group = cred.fsgid == inode_gid || cred.groups.contains(&inode_gid);
    let keeps_sgid = in_group
        || crate::security::has_capability(&cred, crate::security::CAP_FSETID);
    let mode = if mode & 0o2000 != 0 && !keeps_sgid {
        mode & !0o2000
    } else {
        mode
    };

    let result = inode.op_setattr(setattr_attr::ATTR_MODE, mode as u64, 0);
    if result == 0 {
        // inotify: mode change → IN_ATTRIB. The subject's ISDIR modifier
        // rides on BOTH the parent's named record and the inode's own
        // record (reference fsnotify_change) — LTP inotify10 expects
        // IN_ATTRIB|IN_ISDIR from a chmod on a watched directory.
        let mut ev_mask = ino::IN_ATTRIB;
        if inode.mode.is_directory() {
            ev_mask |= ino::IN_ISDIR;
        }
        let name = vpath.dentry.as_ref().map(|d| d.get_name().into_bytes());
        notify_about(vpath.dentry.as_ref(), Some(inode), ev_mask, name.as_deref(), 0);
        Ok(())
    } else {
        Err(result)
    }
}

/// Change file ownership (chown)
///
/// # Arguments
/// - `pathname`: file path
/// - `uid`: new owner uid (u32::MAX = no change)
/// - `gid`: new owner gid (u32::MAX = no change)
/// - `follow`: follow a final symlink (chown) or act on the link itself
///   (lchown / fchownat AT_SYMLINK_NOFOLLOW)
pub fn vfs_chown(pathname: &str, uid: u32, gid: u32, follow: bool) -> Result<(), i32> {
    check_not_readonly(pathname)?;

    let lookup_flags = if follow { 0 } else { LOOKUP_NOFOLLOW };
    let vpath = path_lookup(pathname, lookup_flags)?;
    let inode = vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    let cred = if let Some(task) = crate::sched::current() {
        task.cred().clone()
    } else {
        crate::process::task::Cred::new_init()
    };
    let inode_uid = inode.uid.load(Ordering::Relaxed);
    let inode_gid = inode.gid.load(Ordering::Relaxed);

    // Linux chown_ok/chgrp_ok (fs/attr.c): CAP_CHOWN holders may set
    // anything; an unprivileged OWNER may re-set its own uid and any gid it
    // belongs to (LTP chown03: nobody chgrps its own file to its own
    // group); everything else is EPERM. The old blanket euid!=0 → EPERM
    // rejected the legal owner case.
    let is_priv = crate::security::has_capability(&cred, crate::security::CAP_CHOWN);
    let owner = cred.euid == inode_uid;
    if !is_priv {
        if uid != u32::MAX && !(owner && uid == inode_uid) {
            return Err(errno::Errno::OperationNotPermitted.as_neg_i32());
        }
        if gid != u32::MAX && !(owner && cred.in_group(gid)) {
            return Err(errno::Errno::OperationNotPermitted.as_neg_i32());
        }
    }

    // Resolve actual uid/gid (u32::MAX means no change)
    let actual_uid = if uid == u32::MAX {
        inode_uid
    } else {
        uid
    };
    let actual_gid = if gid == u32::MAX {
        inode.gid.load(Ordering::Relaxed)
    } else {
        gid
    };

    // POSIX: clear setuid/setgid bits on owner change (per Linux notify_change).
    // Read the CURRENT mode through the filesystem's getattr, not the cached
    // inode mode word: filesystems whose authoritative attributes live in
    // fs-private nodes (devfs entry, tmpfs node) update those in setattr
    // while the cached inode keeps its instantiation-time word — chmod 600
    // followed by chown rewrote the stale 0666 back over the entry.
    let mode = {
        let mut st = crate::fs::Stat::default();
        if inode.op_getattr(&mut st) == 0 {
            st.st_mode
        } else {
            inode.mode.bits()
        }
    };
    // Linux chown_common (fs/open.c) + notify_change: for NON-directories it
    // requests ATTR_KILL_SUID | ATTR_KILL_PRIV UNCONDITIONALLY (even a
    // privileged caller, even when uid/gid are unchanged), plus
    // setattr_should_drop_sgid: S_ISGID is killed when the file is
    // group-executable (mode & S_IXGRP) or the caller is neither in the
    // file's group nor CAP_FSETID-capable. The old code skipped the kill for
    // CAP_FSETID holders and required an id to change — current LTP chown02
    // chowns a 06770 root file to (0,0) and expects 0770, while a 0670 file
    // (no group-execute) keeps its setgid.
    if !inode.mode.is_directory() {
        let mut new_mode = mode;
        if new_mode & 0o4000 != 0 {
            new_mode &= !0o4000; // S_ISUID: always killed on chown
        }
        let in_group_or_capable =
            cred.in_group(inode.gid.load(Ordering::Relaxed))
                || crate::security::has_capability(&cred, crate::security::CAP_FSETID);
        if new_mode & 0o2000 != 0 && ((new_mode & 0o010) != 0 || !in_group_or_capable) {
            new_mode &= !0o2000; // S_ISGID
        }
        if new_mode != mode {
            let _ = inode.op_setattr(setattr_attr::ATTR_MODE, new_mode as u64, 0);
        }
    }

    let result = inode.op_setattr(setattr_attr::ATTR_UID_GID, actual_uid as u64, actual_gid as u64);
    if result == 0 {
        // inotify: owner change → IN_ATTRIB (ISDIR modifier when the
        // subject is a directory, same as chmod above).
        let mut ev_mask = ino::IN_ATTRIB;
        if inode.mode.is_directory() {
            ev_mask |= ino::IN_ISDIR;
        }
        let name = vpath.dentry.as_ref().map(|d| d.get_name().into_bytes());
        notify_about(vpath.dentry.as_ref(), Some(inode), ev_mask, name.as_deref(), 0);
        Ok(())
    } else {
        Err(result)
    }
}

/// Truncate file by path (truncate)
///
/// # Arguments
/// - `pathname`: file path
/// - `new_size`: new file size
pub fn vfs_truncate(pathname: &str, new_size: i64) -> Result<(), i32> {
    check_not_readonly(pathname)?;

    if new_size < 0 {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }

    // RLIMIT_FSIZE: growing the file past the soft limit fails EFBIG
    // before any lookup work (Linux do_truncate checks in
    // truncate_setsize's callers; LTP truncate03 sets the limit in
    // setup and expects the 32MiB truncate to fail EFBIG).
    if let Some(task) = crate::sched::current() {
        let (fsz_cur, _) = task.rlimit(crate::process::task::rlimit_res::FSIZE);
        if fsz_cur != u64::MAX && new_size as u64 > fsz_cur {
            return Err(errno::Errno::FileTooLarge.as_neg_i32());
        }
    }

    let vpath = path_lookup(pathname, 0)?;
    let inode = vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    if inode.mode.is_directory() {
        return Err(errno::Errno::IsADirectory.as_neg_i32());
    }

    // Permission check: need write access
    let cred = if let Some(task) = crate::sched::current() {
        task.cred().clone()
    } else {
        crate::process::task::Cred::new_init()
    };
    if !crate::fs::permission::generic_permission(
        inode,
        crate::fs::permission::MAY_WRITE, &cred,
    ) {
        return Err(errno::Errno::PermissionDenied.as_neg_i32());
    }

    // File leases: truncation conflicts with BOTH read and write leases
    // (Linux break_lease on ATTR_SIZE).
    crate::fs::locks::break_lease(inode, true)
        .map_err(|e| e.as_neg_i32())?;

    let result = inode.op_setattr(setattr_attr::ATTR_SIZE, new_size as u64, 0);
    if result == 0 {
        // inotify: truncate → IN_MODIFY (Linux reports it for every
        // successful truncate, even a size no-op; never IN_ATTRIB).
        let name = vpath.dentry.as_ref().map(|d| d.get_name().into_bytes());
        notify_about(
            vpath.dentry.as_ref(),
            Some(inode),
            ino::IN_MODIFY,
            name.as_deref(),
            0,
        );
        Ok(())
    } else {
        Err(result)
    }
}

/// Truncate open file by fd (ftruncate)
pub fn vfs_ftruncate(fd: usize, new_size: i64) -> Result<(), i32> {
    if new_size < 0 {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }

    // RLIMIT_FSIZE parity with vfs_truncate (Linux do_ftruncate path).
    if let Some(task) = crate::sched::current() {
        let (fsz_cur, _) = task.rlimit(crate::process::task::rlimit_res::FSIZE);
        if fsz_cur != u64::MAX && new_size as u64 > fsz_cur {
            return Err(errno::Errno::FileTooLarge.as_neg_i32());
        }
    }

    let file = get_file_fd(fd).ok_or(errno::Errno::BadFileNumber.as_neg_i32())?;

    // EROFS: fd-based truncate on a read-only mount (Linux mnt_want_write).
    if file_on_readonly_mount(&file) {
        return Err(errno::Errno::ReadOnlyFileSystem.as_neg_i32());
    }

    // Linux do_ftruncate: a VALID fd that is not open for writing is
    // EINVAL (man 2 ftruncate: "fd is not open for writing"); EBADF is
    // only for fds that do not exist (LTP ftruncate03: read_fd EINVAL,
    // bad_fd EBADF).
    let file_flags = file.flags();
    if file_flags.is_readonly() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }

    // Get inode from file
    // SAFETY: file.inode is an UnsafeCell<Option<Arc<Inode>>>; accessing under current task's fd table lock
    let inode_opt = file.get_inode();
    // Sockets and other inode-less files: the fd is valid but the target
    // is not a regular file — EINVAL, not EBADF (LTP ftruncate03 sock_fd).
    let inode = inode_opt.as_ref()
        .ok_or(errno::Errno::InvalidArgument.as_neg_i32())?;

    if inode.mode.is_directory() {
        return Err(errno::Errno::IsADirectory.as_neg_i32());
    }

    // Linux do_ftruncate: only regular files (and dirs, which we already
    // rejected with EISDIR above) are truncatable. A FIFO, socket, or
    // device node must fail with EINVAL instead of running a generic
    // setattr that would fake success.
    if !inode.mode.is_regular_file() {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }

    // File leases: ftruncate conflicts with read AND write leases.
    crate::fs::locks::break_lease(inode, true)
        .map_err(|e| e.as_neg_i32())?;

    let result = inode.op_setattr(setattr_attr::ATTR_SIZE, new_size as u64, 0);
    if result == 0 {
        // inotify: ftruncate → IN_MODIFY (through the File so parent
        // watches get the named event; Linux reports it for every
        // successful ftruncate, even a size no-op).
        crate::fs::inotify::notify_file(&file, ino::IN_MODIFY);
        Ok(())
    } else {
        Err(result)
    }
}

/// Get file/directory status using inode_operations
pub fn vfs_stat(pathname: &str, stat: &mut Stat) -> Result<(), i32> {
    let vpath = path_lookup(pathname, 0)?;
    let inode = vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    // Get inode operations
    if let Some(ops) = inode.ops.as_ref() {
        // INV-VFSOPS-1 dispatcher: getattr when provided, else fall
        // through to the generic fill below (unsupported = 1 forces the
        // fallback, matching the old fn-None fall-through).
        let result = ops.call_getattr(
            inode.as_ref(),
            stat,
            1, // unsupported: not a real errno; the caller falls through
        );
        if result == 0 {
            // st_dev: the filesystem instance's anonymous device
            // (Linux s_dev), stamped centrally over whatever the
            // per-fs getattr wrote — see inode::stat_dev_user.
            stat.st_dev = crate::fs::inode::stat_dev_user(inode.fs_id);
            return Ok(());
        } else if ops.getattr.is_some() {
            return Err(result);
        }
    }

    // Fallback: fill in basic info from inode
    stat.st_dev = crate::fs::inode::stat_dev_user(inode.fs_id);
    stat.st_ino = inode.ino;
    stat.st_mode = inode.mode.bits();
    stat.st_size = 0;
    stat.st_nlink = 1;
    Ok(())
}

// ==================== inode creation ownership helpers ====================
// Linux counterparts: mode_strip_sgid() + inode_init_owner() in fs/inode.c,
// vfs_prepare_mode() in fs/namei.c (commit 1639a49ccdce, "fs: move S_ISGID
// stripping into the vfs_*() helpers") and the CVE-2018-13405 fix
// 0fa3ecd87848 ("Fix up non-directory creation in SGID Directories").
// LTP creat09 checks all three rules below.

const S_ISGID_BIT: u32 = 0o2000;
const S_IXGRP_BIT: u32 = 0o010;

/// Linux in_group_or_capable(idmap, dir, dir->i_gid): true when the caller
/// may keep S_ISGID on a file it creates in a setgid directory — its fsgid
/// (or a supplementary group) matches the directory's gid, or it holds
/// CAP_FSETID.
fn in_group_or_capable_dir(dir_gid: u32) -> bool {
    match crate::sched::current() {
        Some(task) => {
            let cred = task.cred();
            if cred.fsgid == dir_gid || cred.in_group(dir_gid) {
                return true;
            }
            crate::security::has_capability(cred, crate::security::CAP_FSETID)
        }
        None => false,
    }
}

/// Linux mode_strip_sgid() (fs/inode.c): a NEW non-directory keeps S_ISGID
/// only when the requested mode has S_ISGID|S_IXGRP, the parent directory
/// is itself setgid, and the caller is in the parent's group or privileged
/// (CAP_FSETID). Otherwise the S_ISGID bit is stripped before the mode
/// reaches the filesystem — creating a setgid file one does not belong to
/// would be a privilege escalation (CVE-2018-13405; LTP creat09).
pub fn mode_strip_sgid(dir_mode_bits: u32, dir_gid: u32, mode: u32) -> u32 {
    if mode & (S_ISGID_BIT | S_IXGRP_BIT) != (S_ISGID_BIT | S_IXGRP_BIT) {
        return mode;
    }
    // Directories never come through here (vfs_mkdir has its own S_ISGID
    // propagation); the parent must carry S_ISGID for the strip rule.
    if dir_mode_bits & S_ISGID_BIT == 0 {
        return mode;
    }
    if in_group_or_capable_dir(dir_gid) {
        return mode;
    }
    mode & !S_ISGID_BIT
}

/// Linux vfs_prepare_mode() (fs/namei.c) for non-directory creation:
/// S_ISGID strip FIRST, then umask. The umask must not mask away S_IXGRP
/// before the strip decision, or the mandatory-lock-style setgid file
/// (mode 02777 & ~010) would survive against the caller's interest
/// (LTP creat09's umask(S_IXGRP) round).
fn prepare_create_mode(dir_mode_bits: u32, dir_gid: u32, mode: u32, umask: u32) -> u32 {
    let stripped = mode_strip_sgid(dir_mode_bits, dir_gid, mode & 0o7777);
    stripped & !umask
}

/// Linux inode_init_owner() (fs/inode.c) gid rule for a fresh inode: when
/// the parent directory carries S_ISGID, the new entry inherits the
/// directory's gid (directories additionally inherit the S_ISGID bit —
/// handled by vfs_mkdir; non-directories get it STRIPPED by
/// mode_strip_sgid above). Applied post-create through setattr because
/// the per-filesystem create callbacks initialize gid from the caller's
/// fsgid. Mode and gid come from the parent's getattr (a chown'd cached
/// VFS inode keeps its instantiation-time gid — see the vfs_mkdir note).
fn inherit_setgid_dir_gid(parent_inode: &Arc<Inode>, new_inode: &Arc<Inode>) {
    let (parent_mode_bits, parent_gid) = {
        let mut st = crate::fs::Stat::default();
        if parent_inode.op_getattr(&mut st) == 0 {
            (st.st_mode, st.st_gid as u32)
        } else {
            (
                parent_inode.mode.bits(),
                parent_inode.gid.load(core::sync::atomic::Ordering::Relaxed),
            )
        }
    };
    if parent_mode_bits & S_ISGID_BIT == 0 {
        return;
    }
    let keep_uid = new_inode.uid.load(core::sync::atomic::Ordering::Relaxed) as u64;
    let _ = new_inode.op_setattr(
        crate::fs::inode::setattr_attr::ATTR_UID_GID,
        keep_uid,
        parent_gid as u64,
    );
}

///
///
/// # Arguments
/// - filename: file name (must be an absolute path)
/// - flags: O_RDONLY (0), O_WRONLY (1), O_RDWR (2), O_CREAT (0o100), O_EXCL (0o200), O_TRUNC (0o1000)
/// - mode: file permission (used when creating, currently not implemented)
///
/// # Returns
/// Returns file descriptor on success, error code on failure
///
/// # Supported flags
/// - O_RDONLY/O_WRONLY/O_RDWR: read/write mode
/// - O_CREAT: create file if it does not exist
/// - O_EXCL: used with O_CREAT, returns error if file already exists
/// - O_TRUNC: truncate file to empty
/// Open an unnamed temporary file inside `dirpath` (O_TMPFILE semantics).
///
/// Linux creates a fresh inode in the directory with NO directory entry;
/// the descriptor is the only handle until the file is materialized via
/// linkat("/proc/self/fd/N"). Implemented on top of the ordinary create
/// path: create a uniquely-named file, open it, then immediately unlink
/// the name — the descriptor's dentry keeps the inode reachable (POSIX
/// unlink-while-open) and the /proc/[pid]/fd/N magic link resolves to
/// that dentry (see follow_symlink), so linkat re-links it exactly as on
/// Linux (LTP open14 / openat03).
pub fn file_open_tmpfile(dirpath: &str, flags: u32, mode: u32) -> Result<usize, i32> {
    static TMPFILE_SEQ: core::sync::atomic::AtomicU64 =
        core::sync::atomic::AtomicU64::new(0);

    let dir = path_lookup(dirpath, 0)?;
    let dir_inode = dir.inode
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    if !dir_inode.mode.is_directory() {
        return Err(errno::Errno::NotADirectory.as_neg_i32());
    }
    // Creating the inode needs write+search on the directory (Linux
    // O_TMPFILE -> MAY_WRITE|MAY_EXEC on the parent).
    if !crate::fs::permission::inode_permission(
        &dir_inode,
        crate::fs::permission::MAY_WRITE | crate::fs::permission::MAY_EXEC,
    ) {
        return Err(errno::Errno::PermissionDenied.as_neg_i32());
    }

    // Strip the directory-shaped bits; add create-exclusive so the name
    // can never collide. Access mode (O_RDWR/O_WRONLY) passes through.
    let open_flags = (flags & !(FileFlags::O_DIRECTORY as u32
        | 0o20000000 /*__O_TMPFILE*/
        | FileFlags::O_TRUNC as u32))
        | FileFlags::O_CREAT as u32
        | FileFlags::O_EXCL as u32;

    let seq = TMPFILE_SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let unique = alloc::format!(
        ".rux-tmpfile-{}-{}",
        crate::process::current_pid(),
        seq
    );
    let full = if dirpath.ends_with('/') {
        alloc::format!("{}{}", dirpath, unique)
    } else {
        alloc::format!("{}/{}", dirpath, unique)
    };

    let fd = file_open(&full, open_flags, mode)?;

    // Remove the name right away: the directory must report empty (the
    // descriptor holds the inode alive). A failed unlink leaks a name —
    // close the descriptor and surface the error instead.
    if let Err(e) = vfs_unlink(&full) {
        // SAFETY: fd was just installed in the current task's table.
                    let _ = crate::fs::close_file_fd(fd);
        
        return Err(e);
    }
    Ok(fd)
}

pub fn file_open(filename: &str, flags: u32, mode: u32) -> Result<usize, i32> {
    // (unsafe-slim r3) the body runs without an unsafe context: every fs
    // callback goes through the INV-VFSOPS-1 dispatchers.
    // rux:openpath stage timing (the lat_fs open(O_CREAT) campaign):
    // cumulative ns since entry at each stage gate.
    // The openpath stage traces are debug instrumentation (armed only
    // via trace_event=openpath), but the arguments evaluate at the CALL
    // SITE — each stage burned a read_time (lfence + the global
    // TSC-ratchet cacheline lock) per open even with the event off, five
    // clock reads per open(2) on the create hot path. Gate the whole
    // family on one armed probe: no clock reads when unarmed.
    let openpath_on = crate::trace::EVENT_OPENPATH.armed();
    let op_t0 = if openpath_on {
        crate::drivers::timer::read_time()
    } else {
        0
    };
    {
        let o_creat = (flags & FileFlags::O_CREAT) != 0;
        let o_excl = (flags & FileFlags::O_EXCL) != 0;
        let o_trunc = (flags & FileFlags::O_TRUNC) != 0;

        // EROFS before any lookup/write attempt: a write-intent open
        // (O_WRONLY / O_RDWR / O_TRUNC) on a MS_RDONLY mount fails, as does
        // O_CREAT on one (Linux may_open + mnt_want_write; LTP creat06 and
        // the needs_rofs family).
        //
        // NON-REGULAR inodes are exempt from the mount-ro open gate
        // (deferred to below, post-lookup): opening a character device
        // (/dev/null!) O_WRONLY on a read-only MOUNT is legal in the
        // reference — MS_RDONLY on a bind does not make device nodes
        // unwritable at open time. systemd 255's namespace apivfs table
        // binds /dev READ-ONLY into every namespaced service, and the
        // executor's setup_output opens /dev/null O_WRONLY for
        // StandardOutput=null — the open-time EROFS here killed every
        // namespaced service with 209/STDOUT (ub2404 serial evidence).
        let write_intent =
            flags & (FileFlags::O_WRONLY | FileFlags::O_RDWR | FileFlags::O_TRUNC) != 0;
        if o_creat && path_on_readonly_mount(filename) {
            return Err(errno::Errno::ReadOnlyFileSystem.as_neg_i32());
        }
        let mut deferred_rofs_check = false;
        if write_intent && !o_creat && path_on_readonly_mount(filename) {
            deferred_rofs_check = true;
        }

        // O_CREAT atomicity (review 5.1 high): the existence check and the
        // create below must be one atomic step on SMP, or two CPUs racing on
        // the same non-existent name both allocate an inode / directory
        // entry. Bracket the whole sequence with the coarse VFS mutation
        // lock (see VFS_MUTATION_LOCK note for the design choice).
        //
        // KILLABLE (oh-launch round 3): a task SIGKILLed while queued here
        // (de_thread / exit_group teardown of a threading group) unwinds
        // with EINTR instead of parking UNINTERRUPTIBLE forever — the
        // reference's killable namei waits (rwsem/mutex *_killable). The
        // waiter never held the lock, so nothing needs undoing; a healthy
        // caller cannot observe the EINTR (its SIGKILL is delivered at
        // the syscall exit and the task dies), which keeps the ABI clean.
        let _mutation_guard = if o_creat {
            match VFS_MUTATION_LOCK.lock_killable() {
                Some(g) => Some(g),
                None => return Err(errno::Errno::InterruptedSystemCall.as_neg_i32()),
            }
        } else {
            None
        };

        // Step 1: Resolve path through dentry tree
        // O_NOFOLLOW (POSIX): refuse to follow a symlink FINAL component —
        // privileged callers rely on this against symlink tricks, and the
        // flag was previously accepted and silently ignored (the link was
        // followed anyway).
        // O_PATH does NOT change symlink traversal (Linux do_last: only
        // O_NOFOLLOW|O_EXCL stop the follow) — an O_PATH open of a symlink
        // path yields a descriptor for the FOLLOWED TARGET. The old
        // O_PATH-implies-nofollow reading handed back the LINK inode, so
        // systemd's find_executable_full (open(O_PATH) + fstat +
        // S_ISREG on /usr/lib/systemd/systemd-udevd → ../../bin/udevadm)
        // saw mode 0120777, failed fd_verify_regular, and every service
        // whose ExecStart path is a symlink died 203/EXEC (ub2404
        // udevd/journald-chain, flip7 [chain] fstat reg=0, 2026-11-15).
        // readlinkat01's O_PATH|O_NOFOLLOW shape still lands on the link
        // inode — O_NOFOLLOW keeps doing that job alone.
        let lookup_flags = if flags & FileFlags::O_NOFOLLOW != 0 {
            LOOKUP_NOFOLLOW
        } else {
            0
        };
        // inotify: O_TRUNC on a file that already existed fires IN_MODIFY
        // (Linux handle_truncate runs only when the open did NOT create
        // the file — a fresh O_CREAT inode starts empty and stays silent).
        let mut existed_before_trunc = false;
        if openpath_on {
            crate::trace::trace_openpath(
                0,
                if (flags & FileFlags::O_CREAT) != 0 { 1 } else { 0 },
                (crate::drivers::timer::read_time() - op_t0) / 10,
            );
        }
        let (inode, opened_dentry) = match path_lookup(filename, lookup_flags) {
            Ok(vpath) => {
                if o_excl && o_creat {
                    return Err(errno::Errno::FileExists.as_neg_i32());
                }
                let inode = vpath.inode.ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
                if openpath_on {
                    crate::trace::trace_openpath(
                        1,
                        if o_creat { 1 } else { 0 },
                        (crate::drivers::timer::read_time() - op_t0) / 10,
                    );
                }
                // Deferred mount-ro gate (see the header comment): a
                // write-intent open of an EXISTING file fails EROFS on a
                // read-only mount ONLY for regular files (the LTP
                // needs_rofs contract); character/block/fifo/socket nodes
                // open fine — the device layer is not the mount's data.
                if deferred_rofs_check && inode.mode.is_regular_file() {
                    return Err(errno::Errno::ReadOnlyFileSystem.as_neg_i32());
                }
                if flags & (FileFlags::O_NOFOLLOW | FileFlags::O_PATH) != 0
                    && inode.mode.is_symlink()
                    && flags & FileFlags::O_PATH == 0
                {
                    return Err(errno::Errno::TooManySymbolicLinks.as_neg_i32()); // ELOOP
                }
                // /proc/[pid]/ns/<kind> magic link (followed — plain open):
                // the fd IS the namespace reference (Linux nsfs). The
                // syscall-layer string shortcut only covers non-chrooted
                // tasks; the generic walk (used by jailed/pivoted tasks —
                // OH init after its sandbox pivot) lands here via the
                // terminal follow_symlink rule.
                if inode.fs_id == crate::fs::inode::FS_ID_PROCFS
                    && inode.private_data.is_none()
                    && inode.mode.is_symlink()
                {
                    let pid_val = inode.ino / 10000;
                    let rem = inode.ino % 10000;
                    if crate::fs::procfs::pid::is_valid_pid(pid_val)
                        && rem >= crate::fs::procfs::NS_LINK_INO_OFF
                        && rem < crate::fs::procfs::NS_LINK_INO_OFF + 6
                    {
                        if let Some(kind) =
                            crate::process::ns::NsKind::from_index(rem - crate::fs::procfs::NS_LINK_INO_OFF)
                        {
                            let file = crate::process::ns::build_ns_file(
                                pid_val as u32,
                                kind,
                                flags,
                            )
                            .map_err(|e| e)?;
                            return match get_file_fd_install(file) {
                                Some(fd) => Ok(fd),
                                None => {
                                    Err(errno::Errno::TooManyOpenFiles.as_neg_i32())
                                }
                            };
                        }
                    }
                }
                // O_PATH on a symlink: install a descriptor-only File on
                // the link inode (no read/write ops — matches Linux, where
                // only fstat/fchdir-ish/readlinkat(fd,"") use it).
                if flags & FileFlags::O_PATH != 0 && inode.mode.is_symlink() {
                    let file = Arc::new(File::new(FileFlags::new(flags)));
                    file.set_inode(Arc::clone(&inode));
                    if let Some(d) = vpath.dentry.clone() {
                        file.set_dentry(d);
                    }
                    match get_file_fd_install(Arc::clone(&file)) {
                        Some(fd) => return Ok(fd),
                        None => return Err(errno::Errno::TooManyOpenFiles.as_neg_i32()),
                    }
                }
                existed_before_trunc = true;
                (inode, vpath.dentry)
            }
            Err(_e) if o_creat => {
                // Only a genuinely ABSENT name may be created (Linux
                // path_openat: O_CREAT proceeds only on ENOENT). Other
                // lookup failures — ELOOP on a self-referential symlink
                // (LTP creat06/open01 ELOOP cases), ENOTDIR, EACCES —
                // propagate to the caller instead of creating through them.
                if _e != -(errno::constants::ENOENT) {
                    return Err(_e);
                }
                let (parent_path, child_name) = path_parent_and_name(filename)?;
                // O_CREAT|O_EXCL is a NOFOLLOW-style existence probe: a
                // dangling symlink at the final component is EEXIST (the
                // name is taken), never "follow it and create the target"
                // (POSIX open; LTP open10/excl cases).
                if o_excl && !child_name.is_empty() {
                    if let Ok(vp) = path_lookup(filename, LOOKUP_NOFOLLOW) {
                        let _ = vp;
                        return Err(errno::Errno::FileExists.as_neg_i32());
                    }
                }
                let parent_vpath = path_lookup(&parent_path, 0)?;
                let parent_inode = parent_vpath.inode
                    .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
                // A non-directory in the middle of the create path is
                // ENOTDIR, not a permission error (LTP bind01: unix bind
                // under a regular file must fail ENOTDIR; the ops.create
                // lookup below would otherwise surface EPERM/EACCES).
                if !parent_inode.mode.is_directory() {
                    return Err(errno::Errno::NotADirectory.as_neg_i32());
                }
                // DAC: creating an entry requires write+search on the parent
                if !crate::fs::permission::inode_permission(
                    &parent_inode,
                    crate::fs::permission::MAY_WRITE | crate::fs::permission::MAY_EXEC,
                ) {
                    return Err(errno::Errno::PermissionDenied.as_neg_i32());
                }
                let ops = parent_inode.ops.as_ref()
                    .ok_or(errno::Errno::NotADirectory.as_neg_i32())?;
                let new_inode = {
                    // Linux vfs_prepare_mode() (S_ISGID strip then umask) —
                    // the parent's live mode/gid decide both the strip and
                    // the gid inheritance below (cached fields can lag a
                    // chmod/chown of the parent; see the vfs_mkdir note).
                    let (parent_mode_bits, parent_gid) = {
                        let mut st = crate::fs::Stat::default();
                        if parent_inode.op_getattr(&mut st) == 0 {
                            (st.st_mode, st.st_gid as u32)
                        } else {
                            (
                                parent_inode.mode.bits(),
                                parent_inode.gid.load(core::sync::atomic::Ordering::Relaxed),
                            )
                        }
                    };
                    let umask = match crate::sched::current() {
                        Some(task) => task.get_umask(),
                        None => 0o022,
                    };
                    // A default access list on the parent narrows the
                    // mode in the place of the umask (`acl_create`).
                    let mut create_mode = prepare_create_mode(
                        parent_mode_bits,
                        parent_gid,
                        mode,
                        crate::fs::xattr::umask_for(&parent_inode, umask),
                    );
                    let inherited = crate::fs::xattr::acl_create(&parent_inode, &mut create_mode)
                        .map_err(|e| e.as_neg_i32())?;
                    // INV-VFSOPS-1 dispatcher; unsupported errno is EACCES
                    // (the original fn-None branch).
                    let new_inode = ops.call_create(
                        &*parent_inode,
                        child_name.as_bytes(),
                        crate::fs::inode::InodeMode::new(create_mode),
                        Err(errno::Errno::PermissionDenied),
                    ).map_err(|e| e.as_neg_i32())?;
                    crate::fs::xattr::acl_apply(&new_inode, &inherited);
                    // Linux inode_init_owner(): a setgid parent hands its
                    // gid to everything created inside it (LTP creat09,
                    // CVE-2018-13405 family).
                    inherit_setgid_dir_gid(&parent_inode, &new_inode);
                    vfs_dir_epoch_bump();
                    parent_inode.dir_mut_gen_bump();
                    if openpath_on {
                        crate::trace::trace_openpath(
                            2,
                            1,
                            (crate::drivers::timer::read_time() - op_t0) / 10,
                        );
                    }
                    new_inode
                };
                // Cache new dentry (replace stale/negative dentry)
                let mut new_d = None;
                if let Some(ref parent_dentry) = parent_vpath.dentry {
                    let name = String::from(child_name.as_str());
                    parent_dentry.remove_child(&name);
                    let d = Arc::new(Dentry::new(name.clone()));
                    d.set_inode(Arc::clone(&new_inode));
                    d.set_parent(parent_dentry.clone());
                    parent_dentry.add_child(name, d.clone());
                    new_d = Some(d);
                }
                // inotify: file creation via open(O_CREAT) → IN_CREATE on
                // the parent directory (named).
                crate::fs::inotify::notify(
                    Some(&parent_inode),
                    None,
                    ino::IN_CREATE,
                    Some(child_name.as_bytes()),
                    0,
                );
                (new_inode, new_d)
            }
            Err(e) => return Err(e),
        };
        if openpath_on {
            crate::trace::trace_openpath(
                4,
                if (flags & FileFlags::O_CREAT) != 0 { 1 } else { 0 },
                (crate::drivers::timer::read_time() - op_t0) / 10,
            );
        }


        // Directory -> redirect to opendir
        if inode.mode.is_directory() {
            // Linux: opening a directory for WRITING (O_RDWR/O_WRONLY)
            // fails with EISDIR before anything else (LTP open08) — only
            // O_RDONLY (optionally |O_DIRECTORY) is legal on a dir.
            let accmode = flags & FileFlags::O_ACCMODE;
            if accmode != FileFlags::O_RDONLY {
                return Err(errno::Errno::IsADirectory.as_neg_i32());
            }
            return file_opendir(
                filename,
                flags | crate::fs::file::FileFlags::O_DIRECTORY,
            );
        }

        // Device nodes with no bound driver: an ordinary open fails with
        // ENXIO (no such device or address) — not a silent ops-less File
        // whose read/write would return EBADF.
        //
        // Not under O_PATH. The descriptor names the path and opens
        // nothing: do_dentry_open (fs/open.c) returns for O_PATH before
        // the file operations are taken and before ->open() runs, and
        // ->open() is where chrdev_open answers ENXIO for a device number
        // without a driver. systemd binds its inaccessible node (a
        // character device 0:0) over a path and then opens that path
        // O_PATH again to make the bind read-only; refused here, every
        // service with ProtectKernelLogs=yes died with 226/NAMESPACE
        // ("Failed to set up mount namespacing: /dev/kmsg: No such device
        // or address" — systemd-timedated, systemd-resolved, fwupd on
        // Ubuntu 24.04).
        if flags & FileFlags::O_PATH == 0
            && (inode.mode.is_char_device() || inode.mode.is_block_device())
        {
            // INV-VFSOPS-1 dispatcher (None layers identical: no ops).
            let has_ops = match inode.ops {
                Some(o) => o.call_get_file_ops(&*inode).is_some(),
                None => false,
            };
            if !has_ops {
                return Err(errno::Errno::NoSuchDeviceOrAddress.as_neg_i32());
            }
        }

        // DAC: check access mode against the target inode (Linux may_open).
        // O_RDONLY/O_RDWR → MAY_READ; O_WRONLY/O_RDWR/O_TRUNC → MAY_WRITE.
        {
            use crate::fs::permission::{inode_permission, MAY_READ, MAY_WRITE};
            let accmode = flags & FileFlags::O_ACCMODE;
            let mut mask = 0;
            // build_open_flags (fs/open.c): an O_PATH request carries no
            // access mode — the descriptor names the path, it neither reads
            // nor writes. procfs's 0200 nodes (/proc/sysrq-trigger) are
            // therefore openable O_PATH by anyone who may search the
            // directory; systemd's ProtectKernelTunables table does exactly
            // that before binding each node read-only.
            if flags & FileFlags::O_PATH == 0 {
                if accmode == FileFlags::O_RDONLY || accmode == FileFlags::O_RDWR {
                    mask |= MAY_READ;
                }
                if accmode == FileFlags::O_WRONLY || accmode == FileFlags::O_RDWR || o_trunc {
                    mask |= MAY_WRITE;
                }
            }
            if mask != 0 && !inode_permission(&inode, mask) {
                return Err(errno::Errno::PermissionDenied.as_neg_i32());
            }
            // ETXTBSY (reference may_open -> get_write_access vs negative
            // i_writecount): a write-mode (or O_TRUNC) open of a regular
            // file some live process still EXECUTES fails with ETXTBSY —
            // the exec side registered its text hold (deny_write_access
            // analogue; LTP creat07's creat of a running child image).
            if mask & MAY_WRITE != 0
                && inode.mode.is_regular_file()
                && crate::fs::locks::inode_text_hold_count(&inode) > 0
            {
                return Err(errno::Errno::TextFileBusy.as_neg_i32());
            }
        }

        // File leases (P3): a conflicting open blocks while the holder is
        // signalled (SIGIO) and the kernel waits up to fs.lease-break-time
        // before breaking the lease by force (LTP fcntl33). Write leases
        // conflict with ANY open; read leases with write-mode opens.
        // Directories never carry leases (set_lease rejects them).
        if inode.mode.is_regular_file() && flags & FileFlags::O_PATH == 0 {
            let writer = flags & FileFlags::O_ACCMODE != FileFlags::O_RDONLY;
            crate::fs::locks::break_lease(&inode, writer)
            .map_err(|e| e.as_neg_i32())?;
        }

        // O_NOATIME (Linux): requires the caller to OWN the file or hold
        // CAP_FOWNER — a plain unprivileged reader of another user's file
        // gets EPERM (LTP open02).
        if flags & FileFlags::O_NOATIME != 0 {
            let fsuid = crate::sched::current()
                .map(|t| t.cred().fsuid)
                .unwrap_or(0);
            let owner = inode.uid.load(core::sync::atomic::Ordering::Relaxed);
            if fsuid != owner
                && !crate::security::capable(
                    crate::security::capability::CAP_FOWNER,
                )
            {
                return Err(errno::Errno::OperationNotPermitted.as_neg_i32());
            }
        }

        // do_dentry_open (fs/open.c): an O_PATH descriptor carries the
        // path and nothing else — no ->open callback, no file ops, no
        // lease break, and a FIFO is not opened for flow control. procfs's
        // open callback refused every non-write open of the 0200 node
        // /proc/sysrq-trigger, and systemd's ProtectKernelTunables= opens
        // exactly that O_PATH to bind it read-only: each such service's
        // sandbox child died with 226/NAMESPACE (accounts-daemon,
        // systemd-timesyncd, systemd-resolved on Ubuntu 24.04).
        if flags & FileFlags::O_PATH != 0 {
            let file = Arc::new(File::new(FileFlags::new(flags)));
            file.set_inode(Arc::clone(&inode));
            if let Some(d) = opened_dentry.clone() {
                file.set_dentry(d);
            }
            return match get_file_fd_install(Arc::clone(&file)) {
                Some(fd) => Ok(fd),
                None => Err(errno::Errno::TooManyOpenFiles.as_neg_i32()),
            };
        }

        // FIFO (P1 mknod/mkfifo): named-pipe open semantics — a blocking
        // O_RDONLY waits for a writer, a blocking O_WRONLY waits for a
        // reader, O_NONBLOCK applies per POSIX (ENXIO for a writer with no
        // reader). Dispatch AFTER the DAC check, BEFORE the regular-file
        // path, so the pipe data path (not the inode data) serves I/O.
        if inode.mode.is_fifo() {
            let peer = crate::fs::fifo::peer_for(inode.fs_id, inode.ino);
            let file = crate::fs::fifo::fifo_open_file(&peer, flags)?;
            file.set_inode(Arc::clone(&inode));
            if let Some(d) = opened_dentry {
                file.set_dentry(d);
            }
            match get_file_fd_install(Arc::clone(&file)) {
                Some(fd) => {
                    crate::fs::inotify::notify_file(&file, ino::IN_OPEN);
                    return Ok(fd);
                }
                None => return Err(errno::Errno::TooManyOpenFiles.as_neg_i32()),
            }
        }

        // Create File object
        let file_flags = FileFlags::new(flags);
        let file = Arc::new(File::new(file_flags));
        file.set_inode(Arc::clone(&inode));
        // Track the dentry so /proc/self/fd and dirfd-relative lookups can
        // recover the path (fixes File.dentry never being set).
        if let Some(d) = opened_dentry {
            file.set_dentry(d);
        }

        if openpath_on {
            crate::trace::trace_openpath(
                5,
                if (flags & FileFlags::O_CREAT) != 0 { 1 } else { 0 },
                (crate::drivers::timer::read_time() - op_t0) / 10,
            );
        }
        // Get FileOps from inode callback (INV-VFSOPS-1 dispatchers;
        // absent ops map to no-op, matching the original None branches).
        if let Some(ops) = inode.ops {
            if let Some(file_ops) = ops.call_get_file_ops(&*inode) {
                file.set_ops(file_ops);
                // The file's own open hook (the reference's
                // file_operations.open), after the operations are set.
                if let Some(open) = file_ops.open {
                    let result = open(&file);
                    if result != 0 {
                        return Err(result);
                    }
                }
            }
            // Call open callback (e.g., procfs pre-read)
            let result = ops.call_open(&*inode, &*file, 0);
            if result != 0 {
                return Err(result);
            }
        }

        // Handle O_TRUNC via setattr
        let mut trunc_modified = false;
        if o_trunc && inode.mode.is_regular_file() {
            let result = inode.op_setattr(
                crate::fs::inode::setattr_attr::ATTR_SIZE, 0, 0
            );
            if result != 0 {
                return Err(result);
            }
            // inotify: O_TRUNC of an existing inode → IN_MODIFY (Linux
            // fires it even when the size was already 0; only a file this
            // same open created stays silent — hence the existed flag).
            trunc_modified = existed_before_trunc;
        }

        if openpath_on {
            crate::trace::trace_openpath(
                6,
                if (flags & FileFlags::O_CREAT) != 0 { 1 } else { 0 },
                (crate::drivers::timer::read_time() - op_t0) / 10,
            );
        }
        match get_file_fd_install(Arc::clone(&file)) {
            Some(fd) => {
                // inotify: successful open → IN_OPEN (parent watches get
                // the named event through the File's dentry). Linux emits
                // IN_OPEN before the O_TRUNC IN_MODIFY of the same open.
                crate::fs::inotify::notify_file(&file, ino::IN_OPEN);
                if trunc_modified {
                    crate::fs::inotify::notify_file(&file, ino::IN_MODIFY);
                }
                if openpath_on {
                    crate::trace::trace_openpath(
                        3,
                        u64::from((flags & FileFlags::O_CREAT) != 0),
                        (crate::drivers::timer::read_time() - op_t0) / 10,
                    );
                }
                Ok(fd)
            }
            None => Err(errno::Errno::TooManyOpenFiles.as_neg_i32()),
        }
    }
}

/// Open `path` read-only through the VFS and return the File WITHOUT
/// installing a descriptor (Linux vm_file semantics for kernel-held
/// references: the Arc outlives any fd number). Unlike `file_open`, this
/// never touches the current task's fdtable, so it also works in early-boot
/// contexts where no fdtable exists yet — the PID-1 exec pins the init and
/// interpreter identities on the exec-time segment VMAs this way, giving
/// /proc/1/maps its path column. A kernel-internal open is also invisible to
/// inotify (no IN_OPEN), matching get_empty_filp-based kernel opens. Dentry
/// and file ops are wired exactly like the fd-installing path so reads
/// through the returned Arc behave as a normal O_RDONLY descriptor.
/// Best-effort: None on lookup failure, a missing inode, or a directory.
pub fn open_file_arc_nofd(path: &str) -> Option<alloc::sync::Arc<File>> {
    // (unsafe-slim r3) plain safe body: path_lookup resolves through the
    // dentry tree and open_file_arc_from_vpath is safe now.
    let vpath = path_lookup(path, 0).ok()?;
    open_file_arc_from_vpath(&vpath)
}

/// Build the kernel-internal read-only File from an ALREADY-RESOLVED
/// VfsPath — the File-construction half of [`open_file_arc_nofd`],
/// split so callers that resolved the path themselves (the exec ladder's
/// single-lookup fast path) do not walk the path a second time. Same
/// semantics: no fdtable slot, invisible to inotify, None on a missing
/// inode or a directory.
///
/// (unsafe-slim r3) un-signed: VfsPath carries Arc'd dentry/inode (the
/// raw `mnt` pointer is never dereferenced here), and every ops call goes
/// through the INV-VFSOPS-1 dispatchers. Hand-verified: safe parameter
/// types, no unsafe ops in the body, no caller contract left to uphold.
pub fn open_file_arc_from_vpath(vpath: &VfsPath) -> Option<alloc::sync::Arc<File>> {
    let inode = vpath.inode.as_ref()?;
    if inode.mode.is_directory() {
        return None;
    }
    let file = alloc::sync::Arc::new(File::new(FileFlags::new(
        FileFlags::O_RDONLY,
    )));
    file.set_inode(alloc::sync::Arc::clone(inode));
    if let Some(d) = vpath.dentry.clone() {
        file.set_dentry(d);
    }
    if let Some(ops) = inode.ops {
        // INV-VFSOPS-1 dispatchers; absent ops map to no-op.
        if let Some(file_ops) = ops.call_get_file_ops(&**inode) {
            file.set_ops(file_ops);
            if let Some(open) = file_ops.open {
                if open(&file) != 0 {
                    return None;
                }
            }
        }
        if ops.call_open(&**inode, &*file, 0) != 0 {
            return None;
        }
    }
    Some(file)
}

///
///
/// # Arguments
/// - fd: file descriptor
///
/// # Returns
/// Returns Ok(()) on success, error code on failure
pub fn file_close(fd: usize) -> Result<(), i32> {
    // (unsafe-slim r3) close_file_fd is a safe fn; the wrapper was vestigial.
    close_file_fd(fd)
}

///
///
/// # Arguments
/// - fd: file descriptor
/// - buf: buffer
/// - count: number of bytes to read
///
/// # Returns
/// Returns number of bytes read on success, error code on failure
pub fn file_read(fd: usize, buf: &mut [u8], count: usize) -> Result<usize, i32> {
    // (unsafe-slim r3) slice-typed dispatch (File::read_slice).
    match get_file_fd(fd) {
        Some(file) => {
            // Mode-bit gate (reference fmode READ check): a descriptor
            // opened write-only must not serve reads — read(2) answers
            // EBADF (LTP read02 family; the kselftest divergence pin
            // 2026-11-30 saw the read served).
            if file.flags().bits() & crate::fs::file::FileFlags::O_ACCMODE
                == crate::fs::file::FileFlags::O_WRONLY
            {
                return Err(errno::Errno::BadFileNumber.as_neg_i32());
            }
            let read_count = count.min(buf.len());
            let result = file.read_slice(&mut buf[..read_count]);
            if result < 0 {
                Err(result as i32)
            } else {
                Ok(result as usize)
            }
        }
        None => {
            Err(errno::Errno::BadFileNumber.as_neg_i32())
        }
    }
}

///
///
/// # Arguments
/// - fd: file descriptor
/// - buf: buffer
/// - count: number of bytes to write
///
/// # Returns
/// Returns number of bytes written on success, error code on failure
pub fn file_write(fd: usize, buf: &[u8], count: usize) -> Result<usize, i32> {
    // (unsafe-slim r3) slice-typed dispatch (File::write_slice).
    match get_file_fd(fd) {
        Some(file) => {
            // Mode-bit gate (reference fmode WRITE check): a descriptor
            // opened read-only must not serve writes — write(2) answers
            // EBADF.
            if file.flags().bits() & crate::fs::file::FileFlags::O_ACCMODE
                == crate::fs::file::FileFlags::O_RDONLY
            {
                return Err(errno::Errno::BadFileNumber.as_neg_i32());
            }
            let write_count = count.min(buf.len());
            let result = file.write_slice(&buf[..write_count]);
            if result < 0 {
                Err(result as i32)
            } else {
                Ok(result as usize)
            }
        }
        None => {
            Err(errno::Errno::BadFileNumber.as_neg_i32())
        }
    }
}

/// Get file status by fd (fstat)
pub fn file_stat(fd: usize, stat: &mut Stat) -> Result<(), i32> {
    // (unsafe-slim r3) the inode cell read goes through File::get_inode
    // (write-once cell, safe accessor).
    {
        let file = match get_file_fd(fd) {
            Some(f) => f,
            None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
        };
        let inode = match file.get_inode() {
            Some(i) => i,
            None => {
                // Anonymous file description (pipe ends, kernel console):
                // no VFS inode, but fstat(2) must still succeed with a
                // real, distinct identity — Linux stats pipes on pipefs
                // and the console on devfs. Without this, fstat failed
                // with EBADF and userspace same-file checks misbehaved
                // (coreutils cat: "input file is output file" on every
                // `x | cat` pipeline, silently dropping the data).
                if crate::fs::pipe::pipe_file_stat(&file, stat).is_some() {
                    return Ok(());
                }
                // Sockets (all families) install inode-less Files too;
                // they must stat as S_IFSOCK or clients that probe the
                // fd shape give up capabilities — sd-bus's
                // sd_is_socket() decides unix-fd NEGOTIATION on it
                // (gdmr71 session-fifo hunt: without this every
                // fd-carrying sd-bus send returned EOPNOTSUPP).
                if crate::net::socket::socket_file_stat(&file, stat).is_some() {
                    return Ok(());
                }
                if crate::fs::char_dev::char_dev_file_stat(&file, stat).is_some() {
                    return Ok(());
                }
                // DRM nodes + exported prime (dma-buf) fds: dma-buf must
                // stat as a regular file with st_size == buffer size (the
                // EGL/gbm importers validate through it).
                if crate::drivers::drm::drm_file_stat(&file, stat).is_some() {
                    return Ok(());
                }
                if mem_file_stat(&file, stat).is_some() {
                    return Ok(());
                }
                return Err(errno::Errno::BadFileNumber.as_neg_i32());
            }
        };
        let result = inode.op_getattr(stat);
        if result == 0 {
            // st_dev: the instance's anonymous device (Linux s_dev) —
            // same stamp as vfs_stat (fstat must agree with stat for
            // libmount's is-mounted probes on open fds).
            stat.st_dev = crate::fs::inode::stat_dev_user(inode.fs_id);
            Ok(())
        } else {
            Err(result)
        }
    }
}

/// Get file status by path (for fstatat)
pub fn stat_file_by_path(path: &str, stat: &mut Stat) -> Result<(), i32> {
    vfs_stat(path, stat)
}

/// Get file status by path with lookup flags (for fstatat with AT_SYMLINK_NOFOLLOW)
pub fn stat_file_by_path_with_flags(path: &str, stat: &mut Stat, flags: u32) -> Result<(), i32> {
    let vpath = path_lookup(path, flags)?;
    let inode = vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    // vfs_getattr_nosec(): a filesystem without a getattr operation
    // gets the generic fill from the inode (generic_fillattr), it does
    // not fail. The EINVAL here made every stat/statx of an inode whose
    // ops leave getattr unset fail — /proc/<pid>/fd (PROCFS_DIR_OPS)
    // answered EINVAL to `ls`/`stat`/`statx` while its readdir worked
    // (x86 Ubuntu 24.04, 2026-12-03). Same path as vfs_stat (fstat).
    let result = inode.op_getattr(stat);
    if result == 0 {
        // st_dev: the instance's anonymous device (Linux s_dev) —
        // same stamp as vfs_stat.
        stat.st_dev = crate::fs::inode::stat_dev_user(inode.fs_id);
        Ok(())
    } else {
        Err(result)
    }
}

/// fcntl command constants
///
pub mod fcntl {
    /// Duplicate file descriptor
    pub const F_DUPFD: usize = 0;

    /// Get close-on-exec flag
    pub const F_GETFD: usize = 1;

    /// Set close-on-exec flag
    pub const F_SETFD: usize = 2;

    /// Get file status flags
    pub const F_GETFL: usize = 3;

    /// Set file status flags
    pub const F_SETFL: usize = 4;

    /// Get record lock info (struct flock *)
    pub const F_GETLK: usize = 5;

    /// Set record lock (non-blocking)
    pub const F_SETLK: usize = 6;

    /// Set record lock (blocking)
    pub const F_SETLKW: usize = 7;

    /// 64-bit aliases — on RV64 off_t is already 64-bit and the struct
    /// layout is identical (glibc may use either number).
    pub const F_GETLK64: usize = 12;
    pub const F_SETLK64: usize = 13;
    pub const F_SETLKW64: usize = 14;

    /// Signal I/O owner commands (asm-generic numbering).
    pub const F_SETOWN: usize = 8;
    pub const F_GETOWN: usize = 9;
    pub const F_SETSIG: usize = 10;
    pub const F_GETSIG: usize = 11;
    pub const F_SETOWN_EX: usize = 15;
    pub const F_GETOWN_EX: usize = 16;

    /// Open-file-description record locks (Linux 3.15+).
    pub const F_OFD_GETLK: usize = 36;
    pub const F_OFD_SETLK: usize = 37;
    pub const F_OFD_SETLKW: usize = 38;

    /// Duplicate file descriptor with close-on-exec
    pub const F_DUPFD_CLOEXEC: usize = 1030;

    /// File leases (asm-generic).
    pub const F_SETLEASE: usize = 1024;
    pub const F_GETLEASE: usize = 1025;

    /// Pipe capacity query/resize.
    pub const F_SETPIPE_SZ: usize = 1031;
    pub const F_GETPIPE_SZ: usize = 1032;

    /// memfd seals (memfd_create(2); asm-generic numbering).
    pub const F_ADD_SEALS: usize = 1033;
    pub const F_GET_SEALS: usize = 1034;

    /// FD_CLOEXEC flag value
    pub const FD_CLOEXEC: usize = 1;
}

/// flock lock types (struct flock::l_type).
mod flock_types {
    pub const F_RDLCK: i16 = 0;
    pub const F_WRLCK: i16 = 1;
    pub const F_UNLCK: i16 = 2;
}

/// Resolve a `struct flock` region (l_whence/l_start/l_len) into an
/// absolute byte range `[start, end)`; `end == u64::MAX` means "to EOF"
/// (and tracks EOF as it grows, per POSIX). Returns negative errno on
/// malformed input.
fn resolve_lock_region(
    file: &File,
    l_whence: i16,
    l_start: i64,
    l_len: i64,
) -> Result<(u64, u64), i32> {
    let base: i64 = match l_whence {
        0 => 0, // SEEK_SET
        1 => file.get_pos() as i64, // SEEK_CUR
        2 => {
            // SAFETY: inode is written once at open time; read-only access.
            let inode_opt = file.get_inode();
            match inode_opt.as_ref() {
                Some(inode) => inode.get_size() as i64, // SEEK_END
                None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
            }
        }
        _ => return Err(errno::Errno::InvalidArgument.as_neg_i32()),
    };

    let start = match base.checked_add(l_start) {
        Some(s) if s >= 0 => s as u64,
        _ => return Err(errno::Errno::InvalidArgument.as_neg_i32()),
    };

    let end = if l_len == 0 {
        // l_len == 0: lock from start to EOF (and beyond, if it grows).
        u64::MAX
    } else if l_len > 0 {
        match start.checked_add(l_len as u64) {
            Some(e) => e,
            None => return Err(errno::Errno::InvalidArgument.as_neg_i32()),
        }
    } else {
        // Negative l_len: region ends at l_start and extends backwards.
        match (start as i64).checked_add(l_len) {
            Some(s) if s >= 0 => {
                let end = start;
                let start = s as u64;
                if start >= end {
                    return Err(errno::Errno::InvalidArgument.as_neg_i32());
                }
                return Ok((start, end));
            }
            _ => return Err(errno::Errno::InvalidArgument.as_neg_i32()),
        }
    };

    if end <= start {
        return Err(errno::Errno::InvalidArgument.as_neg_i32());
    }
    Ok((start, end))
}

///
///
/// # Arguments
/// - fd: file descriptor
/// - cmd: fcntl command
/// - arg: command argument
///
/// # Returns
/// Returns command-specific value on success, error code on failure
///
/// # Supported commands
/// - F_DUPFD (0) - Duplicate file descriptor, arg specifies minimum fd
/// - F_GETFD (1) - Get close-on-exec flag
/// - F_SETFD (2) - Set close-on-exec flag
/// - F_GETFL (3) - Get file status flags
/// - F_SETFL (4) - Set file status flags
pub fn file_fcntl(fd: usize, cmd: usize, arg: usize) -> Result<usize, i32> {
    use crate::fs::file::{get_file_fd, get_file_fd_install};

    // (unsafe-slim r3) the body runs without an unsafe context.
    {
        match cmd {
            // F_DUPFD: Duplicate file descriptor
            fcntl::F_DUPFD => {
                // Get original file
                let old_file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };

                // Allocate new file descriptor >= arg
                let fdtable = crate::sched::get_current_fdtable()
                    .ok_or(errno::Errno::BadFileNumber.as_neg_i32())?;
                let new_fd = fdtable.alloc_fd_from(arg)
                    .ok_or(errno::Errno::TooManyOpenFiles.as_neg_i32())?;
                fdtable.install_fd(new_fd, old_file)
                    .map_err(|_| errno::Errno::TooManyOpenFiles.as_neg_i32())?;

                Ok(new_fd)
            }

            // F_DUPFD_CLOEXEC: Duplicate file descriptor with close-on-exec
            fcntl::F_DUPFD_CLOEXEC => {
                // Get original file
                let old_file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };

                // Allocate new file descriptor >= arg
                let fdtable = crate::sched::get_current_fdtable()
                    .ok_or(errno::Errno::BadFileNumber.as_neg_i32())?;
                let new_fd = fdtable.alloc_fd_from(arg)
                    .ok_or(errno::Errno::TooManyOpenFiles.as_neg_i32())?;
                fdtable.install_fd(new_fd, old_file)
                    .map_err(|_| errno::Errno::TooManyOpenFiles.as_neg_i32())?;

                // Set close-on-exec flag on the new fd (per-descriptor)
                fdtable.set_fd_cloexec(new_fd, true);

                Ok(new_fd)
            }

            // F_GETFD: Get close-on-exec flag
            fcntl::F_GETFD => {
                if get_file_fd(fd).is_none() {
                    return Err(errno::Errno::BadFileNumber.as_neg_i32());
                }
                let ft = crate::sched::get_current_fdtable()
                    .ok_or(errno::Errno::BadFileNumber.as_neg_i32())?;
                Ok(if ft.get_fd_cloexec(fd) { fcntl::FD_CLOEXEC } else { 0 })
            }

            // F_SETFD: Set close-on-exec flag
            fcntl::F_SETFD => {
                if get_file_fd(fd).is_none() {
                    return Err(errno::Errno::BadFileNumber.as_neg_i32());
                }
                let ft = crate::sched::get_current_fdtable()
                    .ok_or(errno::Errno::BadFileNumber.as_neg_i32())?;
                // Bit 0 of arg indicates FD_CLOEXEC (per-descriptor)
                ft.set_fd_cloexec(fd, (arg & fcntl::FD_CLOEXEC) != 0);
                Ok(0)  // Return 0 on success
            }

            // F_GETFL: Get file status flags
            fcntl::F_GETFL => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };

                // Return file status flags (access mode)
                Ok(file.flags().bits() as usize)
            }

            // F_SETFL: Set file status flags
            fcntl::F_SETFL => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };

                // Linux semantics: F_SETFL can only modify O_NONBLOCK,
                // O_APPEND, O_ASYNC and O_DIRECT/O_SYNC. EVERY other flag
                // (access mode, O_DIRECTORY, O_NOFOLLOW, ...) keeps its
                // current value — the old code rebuilt the word from just
                // accmode|arg and cleared O_DIRECTORY et al (review 5.1).
                // P2 O_DIRECT: the flag round-trips through F_SETFL (the
                // I/O path does not differentiate buffered vs direct —
                // flush semantics approximate it; documented limitation).
                const SETFL_FLAGS: u32 = crate::fs::file::FileFlags::O_APPEND
                    | crate::fs::file::FileFlags::O_NONBLOCK
                    | crate::fs::file::FileFlags::O_SYNC
                    | crate::fs::file::FileFlags::O_DSYNC
                    | crate::fs::file::FileFlags::O_DIRECT
                    | crate::fs::file::FileFlags::O_ASYNC;

                let current = file.flags().bits();
                let new_flags = (current & !SETFL_FLAGS) | (arg as u32 & SETFL_FLAGS);

                file.set_flags(crate::fs::file::FileFlags::new(new_flags));
                // O_ASYNC bit changed: refresh the pipe fasync registration
                // (registering enables SIGIO delivery, clearing disables).
                crate::fs::pipe::oasync_register_pipe(&file, fd as i32);

                Ok(0)  // Return 0 on success
            }

            // ==================== POSIX record locks (P0-5) ====================
            //
            // struct flock (LP64): { i16 l_type; i16 l_whence; off_t
            // l_start; off_t l_len; pid_t l_pid; } = 32 bytes.
            fcntl::F_GETLK | fcntl::F_GETLK64 | fcntl::F_OFD_GETLK => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                if arg == 0 || !crate::arch::uaccess::access_ok(arg, 32) {
                    return Err(errno::Errno::BadAddress.as_neg_i32());
                }
                let mut fl = [0u8; 32];
                if crate::arch::uaccess_safe::copy_in_t(&mut fl, arg) > 0
                {
                    return Err(errno::Errno::BadAddress.as_neg_i32());
                }
                let l_type = i16::from_le_bytes([fl[0], fl[1]]);
                let l_whence = i16::from_le_bytes([fl[2], fl[3]]);
                let l_start = i64::from_le_bytes(fl[8..16].try_into().unwrap());
                let l_len = i64::from_le_bytes(fl[16..24].try_into().unwrap());

                let exclusive = match l_type {
                    flock_types::F_RDLCK => false,
                    flock_types::F_WRLCK => true,
                    _ => return Err(errno::Errno::InvalidArgument.as_neg_i32()),
                };
                // Access-mode check mirrors F_SETLK's (Linux may_setlk).
                if exclusive && file.flags().is_readonly()
                    || !exclusive && file.flags().is_writeonly()
                {
                    return Err(errno::Errno::BadFileNumber.as_neg_i32());
                }

                let (start, end) = resolve_lock_region(&file, l_whence, l_start, l_len)?;
                // OFD variant: the requester's owner token is the open
                // file description, not the process.
                let owner = if cmd == fcntl::F_OFD_GETLK {
                    crate::fs::locks::LockOwner::Ofd(file.file_id)
                } else {
                    let owner_pid = crate::sched::current()
                        .map(|t| t.tgid())
                        .unwrap_or(0);
                    crate::fs::locks::LockOwner::Pid(owner_pid)
                };

                let out = {
                    let mut out = fl;
                    match crate::fs::locks::posix_test_lock(
                        &file, owner, exclusive, start, end,
                    ) {
                        // First conflicting lock: report it with ABSOLUTE
                        // start (l_whence = SEEK_SET) and l_len = 0 for a
                        // to-EOF tail (POSIX).
                        Some(c) => {
                            let ltype = if c.exclusive {
                                flock_types::F_WRLCK
                            } else {
                                flock_types::F_RDLCK
                            };
                            let len: i64 = if c.end == u64::MAX {
                                0
                            } else {
                                (c.end - c.start) as i64
                            };
                            out[0..2].copy_from_slice(&ltype.to_le_bytes());
                            out[2..4].copy_from_slice(&0i16.to_le_bytes()); // SEEK_SET
                            out[8..16].copy_from_slice(&(c.start as i64).to_le_bytes());
                            out[16..24].copy_from_slice(&len.to_le_bytes());
                            out[24..28].copy_from_slice(&(c.pid as i32).to_le_bytes());
                        }
                        // No conflict: set l_type = F_UNLCK and leave every
                        // other field UNTOUCHED (POSIX; Linux leaves l_pid
                        // at the caller's value — LTP fcntl05 pre-fills
                        // l_pid and expects it preserved).
                        None => {
                            out[0..2].copy_from_slice(&flock_types::F_UNLCK.to_le_bytes());
                        }
                    }
                    out
                };
                if crate::arch::uaccess_safe::copy_out(arg, &out[..32]) > 0
                {
                    return Err(errno::Errno::BadAddress.as_neg_i32());
                }
                Ok(0)
            }

            fcntl::F_SETLK | fcntl::F_SETLK64 | fcntl::F_SETLKW | fcntl::F_SETLKW64
            | fcntl::F_OFD_SETLK | fcntl::F_OFD_SETLKW => {
                let wait = cmd == fcntl::F_SETLKW
                    || cmd == fcntl::F_SETLKW64
                    || cmd == fcntl::F_OFD_SETLKW;
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                if arg == 0 || !crate::arch::uaccess::access_ok(arg, 32) {
                    return Err(errno::Errno::BadAddress.as_neg_i32());
                }
                let mut fl = [0u8; 32];
                if crate::arch::uaccess_safe::copy_in_t(&mut fl, arg) > 0
                {
                    return Err(errno::Errno::BadAddress.as_neg_i32());
                }
                let l_type = i16::from_le_bytes([fl[0], fl[1]]);
                let l_whence = i16::from_le_bytes([fl[2], fl[3]]);
                let l_start = i64::from_le_bytes(fl[8..16].try_into().unwrap());
                let l_len = i64::from_le_bytes(fl[16..24].try_into().unwrap());

                let kind = match l_type {
                    flock_types::F_RDLCK => {
                        // Read lock needs a readable fd.
                        if file.flags().is_writeonly() {
                            return Err(errno::Errno::BadFileNumber.as_neg_i32());
                        }
                        crate::fs::locks::F_RDLCK_KIND
                    }
                    flock_types::F_WRLCK => {
                        // Write lock needs a writeable fd.
                        if file.flags().is_readonly() {
                            return Err(errno::Errno::BadFileNumber.as_neg_i32());
                        }
                        crate::fs::locks::F_WRLCK_KIND
                    }
                    flock_types::F_UNLCK => crate::fs::locks::F_UNLCK_KIND,
                    _ => return Err(errno::Errno::InvalidArgument.as_neg_i32()),
                };

                let (start, end) = resolve_lock_region(&file, l_whence, l_start, l_len)?;
                // Owner token: the process for classic POSIX locks, the
                // open file description for F_OFD_SETLK/W (Linux 3.15+).
                let owner = if cmd == fcntl::F_OFD_SETLK || cmd == fcntl::F_OFD_SETLKW {
                    crate::fs::locks::LockOwner::Ofd(file.file_id)
                } else {
                    let owner_pid = crate::sched::current()
                        .map(|t| t.tgid())
                        .unwrap_or(0);
                    crate::fs::locks::LockOwner::Pid(owner_pid)
                };

                crate::fs::locks::posix_set_lock(&file, owner, kind, start, end, wait)
                    .map(|_| 0)
                    .map_err(|e| e.as_neg_i32())
            }

            // F_SETOWN (8): set the O_ASYNC signal recipient. arg > 0 is a
            // process id, arg < 0 a process group (-pgid), 0 clears.
            fcntl::F_SETOWN => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                let argi = arg as i32;
                if argi != 0 {
                    let (kind, id) = if argi < 0 {
                        (2u8, -argi)
                    } else {
                        (1u8, argi)
                    };
                    // The pid/pgid argument is written in the CALLER's pid
                    // namespace (a container task passes its ns-local pid);
                    // resolve to the global id the O_ASYNC machinery signals
                    // (reference f_setown stores a struct pid resolved in
                    // the caller's ns — LTP pidns13 F_SETOWN(getpid()==1)).
                    let caller_ns = crate::sched::current()
                        .and_then(|t| t.ns_pid.clone());
                    let resolved = if kind == 1 {
                        crate::process::ns::resolve_local_pid_to_global(
                            id as u32,
                            caller_ns.as_ref(),
                        )
                        .map(|g| g as i32)
                    } else {
                        // Process group: the number is the group LEADER's
                        // pid in the caller's ns (pgid convention).
                        // Resolve the leader, store its global pgid.
                        if caller_ns.is_none() {
                            Some(id)
                        } else {
                            crate::process::ns::resolve_local_pid_to_global(
                                id as u32,
                                caller_ns.as_ref(),
                            )
                            .and_then(|leader| {
                                crate::process::find_task_by_pid(leader)
                                    .map(|t| t.pgid() as i32)
                            })
                        }
                    };
                    // Validate the target exists (Linux: ESRCH).
                    let exists = match resolved {
                        Some(gid) if kind == 1 => {
                            crate::process::find_task_by_pid(gid as u32).is_some()
                        }
                        Some(gid) => {
                            let pgid = gid as u32;
                            let found = core::cell::Cell::new(false);
                            crate::process::pid_hash::pid_hash_for_each_task(|task| {
                                if task.pgid() == pgid {
                                    found.set(true);
                                }
                            });
                            found.get()
                        }
                        None => false,
                    };
                    if !exists {
                        return Err(errno::Errno::NoSuchProcess.as_neg_i32());
                    }
                    *file.f_owner.lock() = crate::fs::file::FileOwner {
                        kind,
                        id: resolved.unwrap_or(id),
                    };
                } else {
                    *file.f_owner.lock() = crate::fs::file::FileOwner::none();
                }
                crate::fs::pipe::oasync_register_pipe(&file, fd as i32);
                Ok(0)
            }

            // F_GETOWN (9): positive pid / negative pgid / 0 (none). The
            // number is reported in the READER's pid namespace.
            fcntl::F_GETOWN => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                let o = *file.f_owner.lock();
                let shown = if o.kind == 2 {
                    -(o.id)
                } else if o.id > 0 {
                    crate::sched::current()
                        .and_then(|t| t.ns_pid.clone())
                        .map(|ns| {
                            crate::process::ns::translate_sender_pid_ns(
                                o.id as u32,
                                Some(&ns),
                            ) as i32
                        })
                        .unwrap_or(o.id)
                } else {
                    o.id
                };
                Ok(shown as usize)
            }

            // F_SETSIG (10): O_ASYNC signal number (0 = default SIGIO).
            fcntl::F_SETSIG => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                let sig = arg as i32;
                if sig != 0 && !(1..=64).contains(&sig) {
                    return Err(errno::Errno::InvalidArgument.as_neg_i32());
                }
                file.f_signum.store(sig, core::sync::atomic::Ordering::Relaxed);
                crate::fs::pipe::oasync_register_pipe(&file, fd as i32);
                Ok(0)
            }

            // F_GETSIG (11): the O_ASYNC signal number (0 = SIGIO default).
            fcntl::F_GETSIG => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                Ok(file.f_signum.load(core::sync::atomic::Ordering::Relaxed) as usize)
            }

            // F_SETOWN_EX (15): struct f_owner_ex { i32 type; i32 pid; }.
            // type: 0 = F_OWNER_TID, 1 = F_OWNER_PID, 2 = F_OWNER_PGRP.
            fcntl::F_SETOWN_EX => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                if arg == 0
                    || !crate::arch::uaccess::access_ok(arg, 8)
                {
                    return Err(errno::Errno::BadAddress.as_neg_i32());
                }
                let mut buf = [0u8; 8];
                if crate::arch::uaccess_safe::copy_in_t(&mut buf, arg) > 0
                {
                    return Err(errno::Errno::BadAddress.as_neg_i32());
                }
                let otype = i32::from_le_bytes(buf[0..4].try_into().unwrap());
                let opid = i32::from_le_bytes(buf[4..8].try_into().unwrap());
                // Map f_owner_ex type to our kind: TID→3, PID→1, PGRP→2.
                let kind = match otype {
                    0 => 3u8,
                    1 => 1u8,
                    2 => 2u8,
                    _ => return Err(errno::Errno::InvalidArgument.as_neg_i32()),
                };
                if opid <= 0 {
                    return Err(errno::Errno::InvalidArgument.as_neg_i32());
                }
                // The pid argument is caller-ns-relative; resolve to the
                // global id (same as F_SETOWN above).
                let caller_ns =
                    crate::sched::current().and_then(|t| t.ns_pid.clone());
                let resolved = if caller_ns.is_none() {
                    Some(opid)
                } else if kind == 2 {
                    crate::process::ns::resolve_local_pid_to_global(
                        opid as u32,
                        caller_ns.as_ref(),
                    )
                    .and_then(|leader| {
                        crate::process::find_task_by_pid(leader)
                            .map(|t| t.pgid() as i32)
                    })
                } else {
                    crate::process::ns::resolve_local_pid_to_global(
                        opid as u32,
                        caller_ns.as_ref(),
                    )
                    .map(|g| g as i32)
                };
                // Validate the target exists (Linux: ESRCH).
                let exists = match resolved {
                    Some(gid) if kind == 2 => {
                        let found = core::cell::Cell::new(false);
                        crate::process::pid_hash::pid_hash_for_each_task(|task| {
                            if task.pgid() == gid as u32 {
                                found.set(true);
                            }
                        });
                        found.get()
                    }
                    Some(gid) => {
                        crate::process::find_task_by_pid(gid as u32).is_some()
                    }
                    None => false,
                };
                if !exists {
                    return Err(errno::Errno::NoSuchProcess.as_neg_i32());
                }
                *file.f_owner.lock() = crate::fs::file::FileOwner {
                    kind,
                    id: resolved.unwrap_or(opid),
                };
                crate::fs::pipe::oasync_register_pipe(&file, fd as i32);
                Ok(0)
            }

            // F_GETOWN_EX (16): report the current owner.
            fcntl::F_GETOWN_EX => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                if arg == 0
                    || !crate::arch::uaccess::access_ok(arg, 8)
                {
                    return Err(errno::Errno::BadAddress.as_neg_i32());
                }
                let o = *file.f_owner.lock();
                let otype = match o.kind {
                    3 => 0i32, // F_OWNER_TID
                    1 => 1i32, // F_OWNER_PID
                    2 => 2i32, // F_OWNER_PGRP
                    _ => 1i32, // no owner set: report own pid, F_OWNER_PID
                };
                let opid = if o.kind == 0 {
                    crate::sched::current().map(|t| t.tgid()).unwrap_or(0) as i32
                } else {
                    o.id
                };
                let mut buf = [0u8; 8];
                buf[0..4].copy_from_slice(&otype.to_le_bytes());
                buf[4..8].copy_from_slice(&opid.to_le_bytes());
                if crate::arch::uaccess_safe::copy_out(arg, &buf[..8]) > 0
                {
                    return Err(errno::Errno::BadAddress.as_neg_i32());
                }
                Ok(0)
            }

            // F_SETLEASE (1024): establish/remove a file lease.
            fcntl::F_SETLEASE => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                crate::fs::locks::set_lease(&file, arg as i16)
                    .map(|_| 0)
                    .map_err(|e| e.as_neg_i32())
            }

            // F_GETLEASE (1025): the lease held by this description.
            fcntl::F_GETLEASE => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                Ok(crate::fs::locks::get_lease(&file) as usize)
            }

            // F_GETPIPE_SZ (1032) / F_SETPIPE_SZ (1031): pipe-only (Linux
            // returns EINVAL for any other fd).
            fcntl::F_SETPIPE_SZ => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                crate::fs::pipe::pipe_set_sz(&file, arg)
            }
            fcntl::F_GETPIPE_SZ => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                match crate::fs::pipe::pipe_get_sz(&file) {
                    Some(sz) => Ok(sz),
                    None => Err(errno::Errno::InvalidArgument.as_neg_i32()),
                }
            }

            // F_ADD_SEALS (1033) / F_GET_SEALS (1034): memfd seals
            // (memfd_create(2)). Only memfd files support seals; anything
            // else answers EINVAL (Linux memfd_add_seals/get_seals on a
            // non-shmem file).
            fcntl::F_ADD_SEALS => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                match crate::fs::memfd::add_seals(&file, arg as u32) {
                    Ok(()) => Ok(0),
                    Err(e) => Err(e),
                }
            }
            fcntl::F_GET_SEALS => {
                let file = match get_file_fd(fd) {
                    Some(f) => f,
                    None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
                };
                match crate::fs::memfd::get_seals(&file) {
                    Ok(seals) => Ok(seals as usize),
                    Err(e) => Err(e),
                }
            }

            // Unsupported command: Linux do_fcntl's default is EINVAL
            // (LTP fcntl13/18 pass a bogus cmd and expect EINVAL; the
            // old ENOSYS failed both).
            _ => {
                Err(errno::Errno::InvalidArgument.as_neg_i32())
            }
        }
    }
}

///
///
/// # Arguments
/// - pathname: directory path
/// - mode: directory permissions
///
/// # Returns
/// Returns Ok(()) on success, error code on failure
///
/// - RISC-V: 77 (mkdirat), but we implement simplified mkdir
pub fn file_mkdir(pathname: &str, mode: u32) -> Result<(), i32> {
    vfs_mkdir(pathname, mode)
}

///
///
/// # Arguments
/// - pathname: directory path
///
/// # Returns
/// Returns Ok(()) on success, error code on failure
///
/// - RISC-V: 79
pub fn file_rmdir(pathname: &str) -> Result<(), i32> {
    vfs_rmdir(pathname)
}

///
///
/// # Arguments
/// - pathname: file path
///
/// # Returns
/// Returns Ok(()) on success, error code on failure
///
/// - RISC-V: 74 (unlinkat), but we implement simplified unlink
pub fn file_unlink(pathname: &str) -> Result<(), i32> {
    vfs_unlink(pathname)
}

///
///
/// # Arguments
/// - oldpath: existing file path
/// - newpath: new link path
///
/// # Returns
/// Returns Ok(()) on success, error code on failure
///
/// - RISC-V: 78 (linkat), but we implement simplified link
pub fn file_link(oldpath: &str, newpath: &str) -> Result<(), i32> {
    vfs_link(oldpath, newpath)
}

// ============================================================================
// Directory operations (for getdents64 system call)
// ============================================================================

/// Open directory (for getdents64)
///
/// # Arguments
/// - pathname: directory path
/// - flags: open flags
///
/// # Returns
/// Returns file descriptor on success, error code on failure
pub fn file_opendir(pathname: &str, flags: u32) -> Result<usize, i32> {
    // O_NOFOLLOW: the last component is not followed, as in file_open.
    // A link to a directory is then a link, and not a directory: the
    // answer is ENOTDIR (the reference's do_open with LOOKUP_DIRECTORY),
    // where open() without O_DIRECTORY answers ELOOP. The removal of a
    // directory tree tells a directory from a link to one with this call.
    let lookup_flags = if flags & FileFlags::O_NOFOLLOW != 0 {
        LOOKUP_NOFOLLOW
    } else {
        0
    };
    let vpath = path_lookup(pathname, lookup_flags)?;
    let inode = vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    if !inode.mode.is_directory() {
        return Err(errno::Errno::NotADirectory.as_neg_i32());
    }

    // DAC: listing a directory requires read permission on it
    if !crate::fs::permission::inode_permission(inode, crate::fs::permission::MAY_READ) {
        return Err(errno::Errno::PermissionDenied.as_neg_i32());
    }

    let file_flags = FileFlags::new(flags);
    let file = Arc::new(File::new(file_flags));
    file.set_inode(Arc::clone(&inode));
    // Track the dentry (path recovery for /proc/self/fd, dirfd lookups)
    if let Some(ref d) = vpath.dentry {
        file.set_dentry(d.clone());
    }

    // Get directory file ops from inode callback (INV-VFSOPS-1
    // dispatcher; absent op maps to no-op).
    {
        if let Some(ops) = inode.ops {
            if let Some(dir_ops) = ops.call_get_file_ops(&*inode) {
                file.set_ops(dir_ops);
                // /proc/<pid> directories: attach the pinned pidfd
                // identity at open (these fds are pidfds for
                // pidfd_send_signal / pidfd_getfd / poll-exit, the
                // reference's pre-pidfd_open mechanism). file_opendir
                // has no inode open hook, so the attach lives here.
                if core::ptr::eq(
                    dir_ops as *const _,
                    &crate::fs::procfs::PROC_PIDDIR_OPS as *const _,
                ) {
                    if let Some(data) =
                        crate::fs::pidfd::make_pidfd_data(inode.ino as u32)
                    {
                        crate::fs::pidfd::attach(&file, data);
                    }
                }
            }
        }

        match get_file_fd_install(Arc::clone(&file)) {
            Some(fd) => {
                // inotify: directory open → IN_OPEN|IN_ISDIR (notify_file
                // adds the IN_ISDIR modifier for directories).
                crate::fs::inotify::notify_file(&file, ino::IN_OPEN);
                Ok(fd)
            }
            None => Err(errno::Errno::TooManyOpenFiles.as_neg_i32()),
        }
    }
}

/// F4 route-4 helper: the per-filesystem readdir listing plus the "."
/// and ".." synthesis that used to live inline in file_getdents64 (and
/// re-ran on every call).
///
/// POSIX/Linux: every directory's readdir stream starts with "." and
/// ".." (d_ino "." = the directory itself, ".." = its parent). The
/// per-filesystem readdir callbacks list only real children, so the
/// two dot entries are synthesized here. Tests and userland (find,
/// tar, rsync) rely on their presence.
pub fn getdents_with_dots(
    mut entries: alloc::vec::Vec<VfsDirEntry>,
    dir_ino: Ino,
    parent_ino: u64,
) -> alloc::vec::Vec<VfsDirEntry> {
    let has_dot = entries.iter().any(|e| e.name == b".");
    if has_dot {
        entries
    } else {
        let mut with_dots = alloc::vec::Vec::with_capacity(entries.len() + 2);
        with_dots.push(VfsDirEntry {
            ino: dir_ino,
            name: alloc::vec![b'.'],
            file_type: crate::fs::inode::file_type::DT_DIR,
        });
        with_dots.push(VfsDirEntry {
            ino: parent_ino,
            name: alloc::vec![b'.', b'.'],
            file_type: crate::fs::inode::file_type::DT_DIR,
        });
        with_dots.extend(entries);
        with_dots
    }
}

/// Read directory entries (getdents64)
///
/// # Arguments
/// - fd: directory file descriptor
/// - buf: output buffer
/// - count: buffer size
///
/// # Returns
/// Returns number of bytes read on success, error code on failure
pub fn file_getdents64(fd: usize, buf: &mut [u8], count: usize) -> Result<usize, i32> {
    // (unsafe-slim r3) the inode cell read goes through File::get_inode
    // (write-once cell, safe accessor); fs callbacks use the INV-VFSOPS-1
    // dispatchers below.
    {
        let file = match get_file_fd(fd) {
            Some(f) => f,
            None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
        };

        let inode = match file.get_inode() {
            Some(i) => i,
            None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
        };

        if !inode.mode.is_directory() {
            return Err(errno::Errno::NotADirectory.as_neg_i32());
        }

        // A directory whose dentry went negative (rmdir'd while an fd to it
        // was already open) reports ENOENT, not its (stale) entry list —
        // Linux ext4_rmdir empties the directory block, so readdir returns
        // ENOENT (LTP getdents02 "directory was unlinked" case).
        // SAFETY: dentry is written once at open time and never mutated.
        let dentry_negative = {
            let dentry_opt = file.get_dentry().cloned();
            dentry_opt.map(|d| d.is_negative()).unwrap_or(false)
        };
        if dentry_negative {
            return Err(errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
        }

        // Call readdir through inode.ops.
        let ops = match inode.ops {
            Some(ops) => ops,
            None => return Err(errno::Errno::BadFileNumber.as_neg_i32()),
        };

        // Incremental filesystems (ext4 — the reference's ext4_readdir
        // shape, getdents lane 2026-11-17) serve getdents64
        // block-at-a-time from the file position, packing dirents
        // straight into the caller's buffer: no whole-directory
        // materialization, no per-open snapshot. The op's position is a
        // directory byte offset and each record's d_off names the
        // resume point, so telldir/seekdir and lseek(fd, 0) restart
        // work unchanged.
        // INV-VFSOPS-1 dispatchers: readdir_fill short-circuits when the
        // filesystem provides it; readdir's unsupported errno is ENOTDIR
        // (the original fn-None branch).
        if let Some(fill) = ops.call_readdir_fill(inode, file.get_pos(), buf) {
            // May sleep in block I/O — no spinlock is held here (the fd
            // table slot was released; the Arc keeps the File alive).
            let (filled, next_pos) = fill?;
            file.set_pos(next_pos);
            return Ok(filled);
        }

        // F4 route-4: cacheable filesystems (INodeOps::readdir_cacheable
        // — ext4, tmpfs: content changes ONLY through the mutation entry
        // points, each of which bumps VFS_DIR_EPOCH) serve repeat calls
        // from a per-open-file snapshot instead of re-materializing the
        // whole directory every call (the old path's 27.6K full
        // re-scans per boot, getdents avg 407 us). Dynamic filesystems
        // (procfs et al.) keep the per-call materialization.
        let epoch_now = if ops.readdir_cacheable {
            Some(vfs_dir_epoch())
        } else {
            None
        };
        let inode_id = Arc::as_ptr(inode) as usize;

        // Hit path: one lock, one Arc clone — no allocation, no readdir.
        let mut cache_hit: Option<alloc::sync::Arc<crate::fs::file::DirentCacheSnapshot>> = None;
        if let Some(epoch) = epoch_now {
            let guard = file.dirent_cache.lock();
            if let Some(snap) = guard.as_ref() {
                if snap.inode_id == inode_id && snap.epoch == epoch {
                    cache_hit = Some(alloc::sync::Arc::clone(snap));
                }
            }
        }

        // Miss path (and every call on a non-cacheable fs): materialize.
        // readdir may sleep in block I/O — no spinlock is held here.
        let fresh_snap: Option<alloc::sync::Arc<crate::fs::file::DirentCacheSnapshot>>;
        if cache_hit.is_none() {
            // INV-VFSOPS-1 dispatcher. errno precedence preserved from the
            // raw form: no readdir op -> ENOTDIR; op ran and answered
            // None (not a directory / error) -> EIO.
            if ops.readdir.is_none() {
                return Err(errno::Errno::NotADirectory.as_neg_i32());
            }
            let base = ops
                .call_readdir(inode)
                .ok_or(errno::Errno::IOError.as_neg_i32())?;
            let parent_ino = {
                // SAFETY: dentry is written once at open time and never mutated
                let dentry_opt = file.get_dentry().cloned();
                dentry_opt
                    .and_then(|d| d.parent.lock().clone())
                    .and_then(|p| p.inode.lock().clone())
                    .map(|pi| pi.ino)
                    .unwrap_or(inode.ino)
            };
            let entries = getdents_with_dots(base, inode.ino, parent_ino);
            let snap = alloc::sync::Arc::new(crate::fs::file::DirentCacheSnapshot {
                inode_id,
                epoch: epoch_now.unwrap_or(0),
                entries,
            });
            // Store only when the epoch held still through the scan: a
            // mutation racing the readdir means this listing may be a
            // torn mix — serve it for THIS call (the same race the old
            // per-call path had) but do not pin it at a post-mutation
            // epoch, where it would be served stale forever.
            if let Some(e0) = epoch_now {
                if vfs_dir_epoch() == e0 {
                    *file.dirent_cache.lock() = Some(alloc::sync::Arc::clone(&snap));
                }
            }
            fresh_snap = Some(snap);
        } else {
            fresh_snap = None;
        }

        let entries: &alloc::vec::Vec<VfsDirEntry> = cache_hit
            .as_ref()
            .map(|s| &s.entries)
            .unwrap_or_else(|| &fresh_snap.as_ref().unwrap().entries);

        let start_pos = file.get_pos() as usize;
        let mut bytes_written = 0usize;
        let mut current_idx = 0usize;

        for (idx, entry) in entries.iter().enumerate().skip(start_pos) {
            let name = &entry.name;
            let name_len = name.len();
            let dirent_size = (19 + name_len + 1 + 7) & !7;

            if bytes_written + dirent_size > count {
                break;
            }

            let buf_offset = bytes_written;
            buf[buf_offset..buf_offset + 8].copy_from_slice(&entry.ino.to_le_bytes());
            // d_off: absolute offset from directory start (for seekdir/telldir)
            let d_off = (start_pos + current_idx + 1) as u64;
            buf[buf_offset + 8..buf_offset + 16].copy_from_slice(&d_off.to_le_bytes());
            buf[buf_offset + 16..buf_offset + 18].copy_from_slice(&(dirent_size as u16).to_le_bytes());
            buf[buf_offset + 18] = entry.file_type;
            buf[buf_offset + 19..buf_offset + 19 + name_len].copy_from_slice(name);
            buf[buf_offset + 19 + name_len] = 0;

            bytes_written += dirent_size;
            current_idx += 1;
        }

        // Linux behaviour: a buffer too small to hold even ONE entry is
        // EINVAL, not a silent Ok(0) — the old code made telldir-style
        // loops spin forever on a short buffer (review 5.1).
        if bytes_written == 0
            && current_idx == 0
            && start_pos < entries.len()
        {
            return Err(errno::Errno::InvalidArgument.as_neg_i32());
        }

        file.set_pos((start_pos + current_idx) as u64);
        Ok(bytes_written)
    }
}

// ============================================================================
// Memory File (for procfs shortcut)
// ============================================================================

/// In-memory file content (stored in File's private_data)
struct MemFileContent {
    data: alloc::vec::Vec<u8>,
    /// Dynamic-content hook (the procfs mount tables): regenerate
    /// `data` when the file is rewound — Linux seq_file semantics, where
    /// lseek(0) restarts the iterator and a re-read shows CURRENT state
    /// instead of the open-time snapshot. A plain fn pointer (no
    /// allocation): the generator reads the CURRENT task's mount
    /// namespace at call time, so the rewind view is the reader's own.
    regen: Option<fn() -> alloc::vec::Vec<u8>>,
}

/// INV-MEMFILE-1 (unsafe-slim r3): open_mem_file stores an OWNED
/// Box<MemFileContent> in File::private_data (raw via Box::into_raw);
/// these three accessors are the only code that touches it. Identity is
/// guarded by ops == &MEM_FILE_OPS at every call site (the mem_file
/// ops table is only installed by open_mem_file).
fn mem_file_content(file: &File) -> Option<&MemFileContent> {
    // SAFETY: INV-MEMFILE-1 — the pointer, when present, is a live
    // Box<MemFileContent> owned by this File; shared read here.
    let ptr = crate::fs::edges::file_privdata_cell_read(file)?;
    Some(crate::fs::edges::raw_ref(ptr as *const MemFileContent))
}

fn mem_file_content_mut(file: &File) -> Option<&mut MemFileContent> {
    // SAFETY: INV-MEMFILE-1 — sole mutable reach; mem-file ops are the
    // only private_data users for this File.
    let ptr = crate::fs::edges::file_privdata_cell_read(file)?;
    Some(crate::fs::edges::raw_mut(ptr as *mut MemFileContent))
}

/// Take the owned Box back (close path — frees the content).
fn mem_file_take_owned(file: &File) -> Option<alloc::boxed::Box<MemFileContent>> {
    // SAFETY: INV-MEMFILE-1 — take() hands the unique ownership to us.
    let ptr = crate::fs::edges::file_privdata_ptr_take(file)?;
    Some(crate::fs::edges::box_take(ptr as *mut MemFileContent))
}

/// Read operation for memory files
fn mem_file_read(file: &File, buf: &mut [u8]) -> isize {
    match mem_file_content(file) {
        Some(content) => {
            let offset = file.get_pos() as usize;
            let remaining = content.data.len().saturating_sub(offset);
            let to_read = remaining.min(buf.len());
            buf[..to_read].copy_from_slice(&content.data[offset..offset + to_read]);
            file.set_pos((offset + to_read) as u64);
            to_read as isize
        }
        None => 0,
    }
}

/// Stat a memory file (procfs shortcut content, open_mem_file): Linux
/// stats /proc files as S_IFREG with the generated content as size.
/// fstat(2) on these used to fall through to EBADF, so every coreutils
/// `cat/grep/ps /proc/<pid>/<file>` failed with "Bad file descriptor"
/// even though the open had succeeded (anonymous file, no VFS inode).
pub fn mem_file_stat(file: &File, stat: &mut crate::fs::Stat) -> Option<i32> {
    let ops = file.get_ops()?;
    if !core::ptr::eq(ops as *const _, &MEM_FILE_OPS as *const _) {
        return None;
    }
    // INV-MEMFILE-1 accessor (ops identity checked above).
    let content = mem_file_content(file)?;
    let ptr = content as *const MemFileContent;
    let size = content.data.len();
    // Generated procfs content files belong to the procfs instance's
    // device (Linux stats them on proc's s_dev — never 0).
    stat.st_dev = crate::fs::inode::stat_dev_user(crate::fs::inode::FS_ID_PROCFS);
    // Distinct identity per content instance (the raw pointer is unique).
    stat.st_ino = ptr as usize as u64;
    stat.st_nlink = 1;
    stat.st_uid = 0;
    stat.st_gid = 0;
    stat.st_rdev = 0;
    stat.st_size = size as i64;
    stat.st_blocks = (size as u64).div_ceil(512) as i64;
    stat.st_blksize = 4096;
    stat.set_regular_file();
    // procfs tree files are 0444 (oom_score_adj 0644) — read-only here.
    stat.st_mode |= 0o444;
    Some(0)
}

/// Lseek operation for memory files
fn mem_file_lseek(file: &File, offset: isize, whence: i32) -> isize {
    let Some(content) = mem_file_content_mut(file) else {
        return -9; // EBADF
    };
    let file_size = content.data.len() as isize;
        // The reference seq_lseek (fs/seq_file.c) rejects only a negative
        // result: any non-negative position is valid, and a position past
        // the content is just EOF on read (the reads saturate). The old
        // `> file_size` bound EINVAL'd SEEK_SET(1) on a 0-size file.
    let new_offset = match whence {
        0 => offset,
        // checked_add: overflow answers EINVAL, not a panic.
        1 => match (file.get_pos() as isize).checked_add(offset) {
            Some(v) => v,
            None => return -22,
        },
        2 => match file_size.checked_add(offset) {
            Some(v) => v,
            None => return -22,
        },
        _ => return -22,
    };
    if new_offset < 0 {
        return -22;
    }
    // seq_file rewind semantics for dynamic content (the mount
    // tables): a rewind re-runs the generator, so readers that
    // keep the fd open and re-read (systemd v255's sandbox
    // setup loop, bind_remount_recursive_with_mountinfo) see the
    // mounts made since the last read instead of a stale
    // snapshot (which made the loop re-bind 32x and fail every
    // ProtectHostname spawn with EBUSY, ub2404 2026-11-15).
    if new_offset == 0 {
        if let Some(regen) = content.regen {
            content.data = regen();
        }
    }
    file.set_pos(new_offset as u64);
    new_offset
}

/// Close operation for memory files
fn mem_file_close(file: &File) -> i32 {
    // INV-MEMFILE-1 accessor: take + drop the owned Box.
    drop(mem_file_take_owned(file));
    0
}

/// Mem-file poll (seq_poll parity): read-only procfs snapshot files
/// answer DEFAULT_POLLMASK-shaped readiness — always readable/writable
/// as requested. epoll_ctl ADD answers EPERM for poll-less files, so
/// without this op every fd handed out by the /proc read shortcut was
/// un-epollable: systemd's mount monitor (libmount mnt_monitor_get_fd:
/// epoll_ctl of the /proc/self/mountinfo fd — "Failed to acquire watch
/// file descriptor: Operation not permitted") and the swap unit watch
/// (sd_event_add_io(fd, EPOLLPRI) on /proc/swaps — "Failed to watch
/// /proc/swaps: Operation not permitted") both died on it (ub2404
/// graphical boot, ub-gfx 2026-11-17). Reference: Linux seq_file poll
/// unconditionally returns DEFAULT_POLLMASK.
fn mem_file_poll(_file: &File, events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;
    let mut r = 0u16;
    if events & POLLIN != 0 {
        r |= POLLIN | POLLRDNORM;
    }
    if events & POLLOUT != 0 {
        r |= POLLOUT | POLLWRNORM;
    }
    r
}

pub(crate) static MEM_FILE_OPS: FileOps = FileOps::builder()
    .read(mem_file_read)
    .lseek(mem_file_lseek)
    .poll(mem_file_poll)
    .close(mem_file_close)
    .splice(true, true)
    .build();

/// D-6 shape-test accessor: expose the private table to the unit-test
/// group `fileops-caps` without widening the runtime API.
// ============================================================================
// fallocate / utimensat (fs-side helpers)
// ============================================================================

/// fallocate flags (UAPI)
pub const FALLOC_FL_KEEP_SIZE: i32 = 0x01;
pub const FALLOC_FL_PUNCH_HOLE: i32 = 0x02;

/// Filesystem-side fallocate by fd. The syscall entry
/// (sys_fallocate in syscall/file.rs) delegates here.
///
/// NOTE (wave-2 boundary): sys_fallocate currently returns success without
/// calling this — wiring it is owned by the syscall-layer agent; the
/// behaviour lives here so the change is one call away.
#[allow(dead_code)]
pub fn vfs_fallocate(fd: usize, mode: i32, offset: u64, len: u64) -> Result<(), i32> {
    let file = get_file_fd(fd).ok_or(errno::Errno::BadFileNumber.as_neg_i32())?;

    if !file.flags().is_writeonly() && file.flags().is_readonly() {
        return Err(errno::Errno::BadFileNumber.as_neg_i32());
    }

    // SAFETY: inode is written once at open time; read-only access here.
    let inode_opt = file.get_inode();
    let inode = inode_opt.as_ref()
        .ok_or(errno::Errno::BadFileNumber.as_neg_i32())?;

    if !inode.mode.is_regular_file() {
        return Err(errno::Errno::DeviceOrResourceBusy.as_neg_i32());
    }

    // tmpfs: fallocate(2) with shmem semantics (falloc-wedge lane,
    // 2026-11-16): mode=0 MATERIALIZES zero pages for the range under
    // the mount's page budget (the reference allocates; Rux used to only
    // grow the logical size, so a write into the "preallocated" range of
    // a full tmpfs failed ENOSPC — LTP fallocate05/06's tmpfs
    // iterations), PUNCH_HOLE|KEEP_SIZE discards the range's pages
    // (byte-granular, budget returned — the dealloc step of the same
    // tests). Other flag bits stay EOPNOTSUPP. journald v255's
    // fallocate(fd, 0, 0, len) preallocation (the reason this arm
    // exists) still succeeds — now with the pages actually reserved.
    if core::ptr::eq(
        inode.ops.unwrap_or(&crate::fs::ext4::EXT4_INODE_OPS) as *const _,
        &crate::fs::tmpfs::TMPFS_INODE_OPS as *const _,
    ) {
        const KEEP_SIZE: i32 = crate::fs::ext4::FALLOC_FL_KEEP_SIZE;
        const PUNCH_HOLE: i32 = crate::fs::ext4::FALLOC_FL_PUNCH_HOLE;
        if mode & !(KEEP_SIZE | PUNCH_HOLE) != 0 {
            return Err(errno::Errno::OperationNotSupported.as_neg_i32());
        }
        // SAFETY: private_data holds an Arc<TmpfsNode> placed by
        // tmpfs_make_inode; ManuallyDrop borrows the strong count
        // without claiming it.
        let node = core::mem::ManuallyDrop::new(crate::fs::edges::arc_take(
            inode.private_data.unwrap() as *const crate::fs::tmpfs::TmpfsNode,
        ));
        if mode & PUNCH_HOLE != 0 {
            // vfs_fallocate: PUNCH_HOLE without KEEP_SIZE is EINVAL.
            if mode & KEEP_SIZE == 0 {
                return Err(errno::Errno::InvalidArgument.as_neg_i32());
            }
            // shmem_fallocate: the write seals refuse a punch hole.
            node.seal_check_fallocate(true, offset.saturating_add(len))?;
            // Clamp to EOF (shmem_punch_range shape): bytes past the
            // logical size are already holes.
            let size = inode.size.load(core::sync::atomic::Ordering::Acquire);
            let punched = core::cmp::min(len, size.saturating_sub(offset));
            node.punch_hole(offset as usize, punched as usize);
            return Ok(());
        }
        // shmem_fallocate: a range that ends past the size is refused
        // under F_SEAL_GROW; the write seals do not stop an allocation.
        node.seal_check_fallocate(false, offset.saturating_add(len))?;
        node.fallocate_alloc(offset as usize, len as usize)?;
        if mode & KEEP_SIZE == 0 {
            let end = offset.saturating_add(len);
            if end > inode.size.load(core::sync::atomic::Ordering::Acquire) {
                node.truncate(end as usize);
                inode.size.store(end, core::sync::atomic::Ordering::Release);
            }
        }
        return Ok(());
    }

    // A punch hole frees the blocks of its range: the direct reads in
    // flight on the inode finish first, and none begins until the punch is
    // over (fs::dio). The wait is made here, before the punch takes the
    // ext4 big lock: a read in flight may sleep on that lock.
    let dio_gate = (mode & crate::fs::ext4::FALLOC_FL_PUNCH_HOLE != 0)
        .then(|| crate::fs::dio::gate(inode));
    if let Some(gate) = &dio_gate {
        gate.wait();
    }

    // Route to the filesystem implementation (ext4).
    let fs_ptr = inode.private_data
        .ok_or(errno::Errno::FunctionNotImplemented.as_neg_i32())?;
    // Only ext4 inodes carry a filesystem pointer we can dispatch through;
    // verify via the ops table identity.
    if !core::ptr::eq(inode.ops.unwrap_or(&crate::fs::ext4::EXT4_INODE_OPS) as *const _, &crate::fs::ext4::EXT4_INODE_OPS as *const _) {
        return Err(errno::Errno::FunctionNotImplemented.as_neg_i32());
    }
    crate::fs::ext4::ext4_fallocate_on(
        inode.ino as u32,
        mode,
        offset,
        len,
        Some(fs_ptr as *const crate::fs::ext4::Ext4FileSystem),
    )?;

    // Cache coherence: ext4_fallocate writes the on-disk inode directly —
    // the VFS inode's size and the cached Ext4Inode box (inode.sb) still
    // hold the pre-allocation size, so a subsequent read(2) through ANY
    // open fd saw EOF at the old size (reads of a fallocated file
    // returned 0 bytes). Refresh both caches. PUNCH included (falloc-wedge
    // lane, 2026-11-16): the punch rebuilds the on-disk extent tree, but
    // reads resolve through the cached Ext4Inode box — a stale cached
    // tree kept serving the punched blocks' old bytes (LTP fallocate06's
    // clear-check, run/shell-punch5: hole-nonzero=32 with the on-disk map
    // already holed). Size refresh stays gated on !KEEP_SIZE (a KEEP_SIZE
    // punch must not move the published size); the map/block-count
    // refresh is unconditional.
    //
    // NO page-cache invalidation here (falloc-wedge root cause,
    // 2026-11-16): this epilogue used to call invalidate_inode on the
    // WHOLE inode after refreshing the map from disk. For a file with
    // still-dirty DELAYED-ALLOCATION pages (written before the fallocate,
    // not yet flushed) that dropped the only copy of already-acknowledged
    // writes while the refreshed map reverted to the on-disk (blockless)
    // state — reads returned zeros and the later fsync had nothing left
    // to flush (punchprobe3: sample@0 goes 1 -> 0 across a plain mode-0
    // fallocate with NO flush involved; identical on the root ext4 and on
    // loop-stacked ext2; the LTP fallocate05/06 fail faces). The allocate
    // path never changes the content of existing pages (Linux fallocate
    // does not touch the page cache at all); the punch path owns its own
    // RANGE-bounded cache discipline inside ext4_fallocate_on
    // (invalidate_inode_span + writeback_update_range_stale — never the
    // whole inode).
    //
    // Size refresh never SHRINKS the live size: buffered writes publish
    // the VFS size immediately while the disk inode lags (delayed
    // allocation), so the freshly-read disk size can be SMALLER than the
    // live one — storing it would logically truncate the file and turn
    // the dirty tail into past-EOF discards at the next flush (the same
    // data-loss family, size-regression face).
    {
        let keep_size = mode & crate::fs::ext4::FALLOC_FL_KEEP_SIZE != 0;
        let fs_ptr2 = fs_ptr as *const crate::fs::ext4::Ext4FileSystem;
        // fs_ptr2 is the ext4 instance from inode.private_data.
        let fs_ref2 = crate::fs::edges::raw_ref(fs_ptr2);
        if let Ok(fresh) = fs_ref2.read_inode(inode.ino as u32) {
            if !keep_size {
                let live = inode.size.load(core::sync::atomic::Ordering::Acquire);
                if fresh.size > live {
                    inode.size.store(fresh.size, core::sync::atomic::Ordering::Release);
                }
            }
            // inode.sb is the Box<Ext4Inode> cached at open.
            if let Some(ptr) = inode.sb {
                let cached =
                    crate::fs::edges::raw_mut(ptr as *mut crate::fs::ext4::inode::Ext4Inode);
                cached.block = fresh.block;
                if !keep_size && fresh.size > cached.size {
                    cached.size = fresh.size;
                }
                cached.blocks = fresh.blocks;
                cached.mtime = fresh.mtime;
                cached.ctime = fresh.ctime;
            }
        }
    }
    Ok(())
}

/// Filesystem-side utimensat: update atime/mtime of a path. `times` carries
/// (atime_sec, mtime_sec); UTIME_NOW is expressed by passing None for a
/// component. Minimal mtime-first implementation (review 5.5: utimensat
/// 实现——至少 mtime 更新); the syscall entry
/// (sys_futimesat/sys_utimensat in syscall/file.rs) currently ignores
/// timestamps — wiring is owned by the syscall-layer agent.
#[allow(dead_code)]
pub fn vfs_utimensat(pathname: &str, atime: Option<u64>, mtime: Option<u64>) -> Result<(), i32> {
    vfs_utimensat_ex(pathname, atime, mtime, true)
}

/// utimensat with the permission rule made explicit. Linux do_utimes:
/// - caller supplies BOTH timestamps (explicit times): owner or CAP_FOWNER,
///   otherwise EPERM (LTP utime06 "not file owner" / utimes01 case 6);
/// - times NULL or partially NOW/OMIT (the "fuzz" forms): owner, or the
///   inode must grant WRITE access — EACCES otherwise.
pub fn vfs_utimensat_ex(
    pathname: &str,
    atime: Option<u64>,
    mtime: Option<u64>,
    explicit_times: bool,
) -> Result<(), i32> {
    check_not_readonly(pathname)?;

    let vpath = path_lookup(pathname, 0)?;
    let inode = vpath.inode.as_ref()
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;

    let cred = if let Some(task) = crate::sched::current() {
        task.cred().clone()
    } else {
        crate::process::task::Cred::new_init()
    };
    let inode_uid = inode.uid.load(Ordering::Relaxed);
    let owner_or_cap = cred.euid == inode_uid
        || cred.euid == 0
        || crate::security::has_capability(&cred, crate::security::CAP_FOWNER);
    if !owner_or_cap {
        if explicit_times {
            return Err(errno::Errno::OperationNotPermitted.as_neg_i32());
        }
        // Fuzz forms need write permission (inode_permission MAY_WRITE).
        if !crate::fs::permission::generic_permission(
            inode,
            crate::fs::permission::MAY_WRITE,
            &cred,
        ) {
            return Err(errno::Errno::PermissionDenied.as_neg_i32());
        }
    }

    if let Some(m) = mtime {
        let _ = inode.op_setattr(crate::fs::inode::setattr_attr::ATTR_MTIME, m, 0);
    }
    if let Some(a) = atime {
        let _ = inode.op_setattr(crate::fs::inode::setattr_attr::ATTR_ATIME, a, 0);
    }
    // inotify: timestamp change → IN_ATTRIB.
    let name = vpath.dentry.as_ref().map(|d| d.get_name().into_bytes());
    notify_about(vpath.dentry.as_ref(), Some(inode), ino::IN_ATTRIB, name.as_deref(), 0);
    Ok(())
}

// ============================================================================
// ProcFS Directory (for /proc/[pid]/fd/ shortcut)
// ============================================================================

/// Synthetic INodeOps for procfs directory shortcuts (e.g., /proc/[pid]/fd/)
/// Synthetic INodeOps for procfs directory shortcuts (e.g. /proc/[pid]/fd/).
/// pub(crate): procfs reuses it for the /proc/[pid]/fd lookup-layer inode.
pub(crate) static PROCFS_DIR_OPS: INodeOps = INodeOps {
    lookup: Some(crate::fs::procfs::procfs_fd_dir_lookup),
    create: None,
    link: None,
    unlink: None,
    symlink: None,
    mkdir: None,
    rmdir: None,
    mknod: None,
    rename: None,
    readlink: None,
    get_file_ops: None,
    readdir: Some(procfs_dir_readdir),
    readdir_fill: None,
    readdir_cacheable: false,
    open: None,
    permission: None,
    getattr: None,
    setattr: None,
    iget: Some(crate::fs::procfs::procfs_fd_dir_iget),
    destroy_inode: None,
};

/// Readdir callback for synthetic procfs directories.
/// Reads PID from inode.private_data, calls procfs::pid::list_fds().
// SAFETY: private_data stores a valid PID value; list_fds is a safe fallible function
fn procfs_dir_readdir(inode: &Inode) -> Option<alloc::vec::Vec<VfsDirEntry>> {
    let pid = inode.private_data? as u64;
    let fds = crate::fs::procfs::pid::list_fds(pid);

    let entries: alloc::vec::Vec<VfsDirEntry> = fds.iter().map(|(fd, _path)| {
        VfsDirEntry {
            ino: *fd as u64,
            name: alloc::format!("{}", fd).into_bytes(),
            file_type: crate::fs::inode::file_type::DT_LNK,
        }
    }).collect();

    Some(entries)
}

/// Open a synthetic procfs directory (e.g., /proc/[pid]/fd/), return fd.
///
/// Creates a File backed by a synthetic Inode with readdir support.
pub fn open_procfs_dir(pid: u64, flags: u32) -> Result<usize, i32> {
    // PROCFS_DIR_OPS is a static INodeOps with well-defined callbacks.
    let mut inode = Inode::new(
        pid,
        InodeMode::new(InodeMode::S_IFDIR | 0o555),
    );
    inode.ops = Some(&PROCFS_DIR_OPS);
    inode.private_data = Some(pid as *mut u8);

    let file = alloc::sync::Arc::new(File::new(FileFlags::new(flags)));
    crate::fs::edges::file_inode_install(&file, alloc::sync::Arc::new(inode));

    get_file_fd_install(file).ok_or(errno::Errno::TooManyOpenFiles.as_neg_i32())
}

/// Open a memory-backed file with given content, return fd
pub fn open_mem_file(data: alloc::vec::Vec<u8>, flags: u32) -> Result<usize, i32> {
    open_mem_file_regen(data, flags, None)
}

/// open_mem_file with a rewind-regeneration hook (see MemFileContent::
/// regen). Used for the procfs mount tables served through the openat
/// read-only shortcut: their readers rewind and re-read expecting
/// CURRENT table state (Linux seq_file iterator restart on lseek(0)).
pub fn open_mem_file_regen(
    data: alloc::vec::Vec<u8>,
    flags: u32,
    regen: Option<fn() -> alloc::vec::Vec<u8>>,
) -> Result<usize, i32> {
    // MEM_FILE_OPS is a static FileOps; set_ops/set_private_data are the
    // safe installers (pre-publication writes — the File's own INV);
    // Box::into_raw is safe Rust (pointer cast only).
    {
        let file = Arc::new(File::new(FileFlags::new(flags)));
        file.set_ops(&MEM_FILE_OPS);
        let content = alloc::boxed::Box::new(MemFileContent {
            data,
            regen,
        });
        file.set_private_data(alloc::boxed::Box::into_raw(content) as *mut u8);
        get_file_fd_install(file).ok_or(errno::Errno::TooManyOpenFiles.as_neg_i32())
    }
}

/// F_GETPIPE_SZ / F_SETPIPE_SZ: report/resize the pipe capacity.
/// The request is page-rounded; buffered data is preserved (a shrink
/// below the buffered bytes fails EBUSY, a grow past fs.pipe-max-size
/// without CAP_SYS_RESOURCE fails EPERM — Linux pipe_set_size). LTP
/// pipe2_04 shrinks to page size and expects F_GETPIPE_SZ to agree.
pub fn pipe_fcntl(file: &File, cmd: usize, arg: usize) -> Result<i64, i32> {
    const F_GETPIPE_SZ: usize = 1032;
    const F_SETPIPE_SZ: usize = 1031;
    match cmd {
        F_GETPIPE_SZ => Ok(crate::fs::pipe::pipe_get_sz(file)
            .ok_or(-(crate::errno::constants::EINVAL as i32))? as i64),
        F_SETPIPE_SZ => {
            crate::fs::pipe::pipe_set_sz(file, arg).map(|sz| sz as i64)
        }
        _ => Err(-22),
    }
}
