//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Namespaces (U1c) — systemd-style service isolation.
//!
//! Six namespace kinds following the Linux model:
//! - `UtsNamespace`   — hostname / domainname (fully isolated storage)
//! - `MountNamespace` — private mount table (copy-on-write Vec of entries;
//!   the dentry-level VFS remains global — recorded divergence)
//! - `PidNamespace`   — nested PID numbering; a task carries its ns-local
//!   pid (`Task::ns_local_pid`) plus the ns pointer; kill/wait translate
//! - `NetNamespace`   — stub (devices/addresses stay global)
//! - `IpcNamespace`   — stub (SysV IPC objects stay global)
//! - `UserNamespace`  — the uid and gid maps are kept and written through
//!   /proc/[pid]/{uid_map,gid_map} under the reference's rules
//!   (process/idmap.rs); credentials and file owners are not translated
//!   through them yet
//!
//! `None` in a Task ns slot means "initial namespace" — every accessor
//! falls back to the lazily created init instance, so boot-time tasks and
//! kernel threads need no explicit wiring.
//!
//! Syscalls: unshare(2), setns(2) (here); /proc/[pid]/ns/{kind} magic
//! symlinks + ns fds (open intercepted in sys_openat) live here too.

#![forbid(unsafe_code)]
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::idmap::IdMap;
use crate::sync::spinlock::Spinlock;

// ============================================================================
// CLONE_NEW* flag values (mirror process::fork; duplicated so this module
// has no dependency on the fork path)
// ============================================================================

pub const CLONE_NEWNS: u64 = 0x00020000;
pub const CLONE_NEWCGROUP: u64 = 0x02000000;
pub const CLONE_NEWUTS: u64 = 0x04000000;
pub const CLONE_NEWIPC: u64 = 0x08000000;
pub const CLONE_NEWUSER: u64 = 0x10000000;
pub const CLONE_NEWPID: u64 = 0x20000000;
pub const CLONE_NEWNET: u64 = 0x40000000;

/// All namespace-creating CLONE flags.
pub const CLONE_NEWMASK: u64 = CLONE_NEWNS
    | CLONE_NEWCGROUP
    | CLONE_NEWUTS
    | CLONE_NEWIPC
    | CLONE_NEWUSER
    | CLONE_NEWPID
    | CLONE_NEWNET;

// ============================================================================
// UTS namespace — hostname / domainname
// ============================================================================

/// Linux __NEW_UTS_LEN = 64 (65 with NUL; we store without NUL).
pub const UTS_LEN: usize = 64;

pub struct UtsNamespace {
    /// nsfs inode number (unique per namespace instance).
    pub inum: u64,
    /// NUL-terminated hostname buffer.
    pub hostname: Spinlock<[u8; UTS_LEN]>,
    /// NUL-terminated domainname buffer.
    pub domainname: Spinlock<[u8; UTS_LEN]>,
}

impl UtsNamespace {
    fn new(inum: u64) -> Self {
        Self {
            inum,
            hostname: Spinlock::new({
                // Linux init_uts_ns defaults BOTH nodename and domainname
                // to "(none)" (kernel/uts.c) until userspace sets one. An
                // empty default made glibc's gethostname(buf, len) see a
                // zero-length name and succeed where it must fail with
                // ENAMETOOLONG (LTP gethostname02), and loggers recorded
                // an empty hostname on fresh boots.
                let mut h = [0u8; UTS_LEN];
                h[..6].copy_from_slice(b"(none)");
                h
            }),
            // Linux init_uts_ns default domainname is "(none)" — an
            // empty default makes setdomainname-restore fail EINVAL
            // (LTP setdomainname02's cleanup path warns).
            domainname: Spinlock::new({
                let mut d = [0u8; UTS_LEN];
                d[..6].copy_from_slice(b"(none)");
                d
            }),
        }
    }

    /// Write `name` into a fixed UTS buffer (NUL-padded, length-checked).
    /// A full 64-byte name is stored without NUL (Linux __NEW_UTS_LEN).
    fn uts_set(buf: &mut [u8; UTS_LEN], name: &[u8]) -> bool {
        if name.len() > UTS_LEN {
            return false;
        }
        buf[..name.len()].copy_from_slice(name);
        if name.len() < UTS_LEN {
            buf[name.len()] = 0;
        }
        true
    }

    /// Read a fixed UTS buffer as a byte string up to the NUL.
    fn uts_get(buf: &[u8; UTS_LEN]) -> Vec<u8> {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(UTS_LEN);
        Vec::from(&buf[..len])
    }

    pub fn set_hostname(&self, name: &[u8]) -> bool {
        Self::uts_set(&mut self.hostname.lock(), name)
    }

    pub fn get_hostname(&self) -> Vec<u8> {
        Self::uts_get(&self.hostname.lock())
    }

    pub fn set_domainname(&self, name: &[u8]) -> bool {
        Self::uts_set(&mut self.domainname.lock(), name)
    }

    pub fn get_domainname(&self) -> Vec<u8> {
        Self::uts_get(&self.domainname.lock())
    }
}

// ============================================================================
// Mount namespace — private mount table
// ============================================================================

/// One row of the mount table (mirrors the legacy global registry tuple).
#[derive(Clone)]
pub struct MountEntry {
    /// Permanent mount ID (Linux struct mount.mnt_id, allocated once per
    /// mount from a global counter). /proc/self/mountinfo emits THIS id —
    /// the old generator numbered rows POSITIONALLY over ns_get_mounts(),
    /// and ns_register_mount's retain+push moved re-registered rows to
    /// the Vec tail, so the same id re-paired with a different mount
    /// between two reads. systemd's mount monitor diffed those phantom
    /// changes against its table and failed freshly-mounted units
    /// ("Mount process finished, but there is no mount" — the
    /// sys-kernel-tracing class). Ids are stable for the row's life; a
    /// re-registration of the SAME mountpoint (flags refresh, row
    /// relocation) keeps the row's id, like remount keeps mnt_id.
    pub mount_id: u32,
    pub device: String,
    pub mount_point: String,
    pub fs_type: String,
    pub flags: String,
}

/// Global mount-ID allocator (Linux mnt_id_start discipline: monotonic,
/// never reused). Starts above the synthesized boot-layout ids (1-6 in
/// procfs::mounts).
static NEXT_MOUNT_ID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(16);

/// Allocate the next mount ID.
pub fn alloc_mount_id() -> u32 {
    NEXT_MOUNT_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed)
}

pub struct MountNamespace {
    /// nsfs inode number.
    pub inum: u64,
    /// Namespace-private root dentry. Captured at ns creation from the
    /// global VFS root (CLONE_NEWNS does not move "/" — it only private-
    /// copies the mount table). Reserved as the pivot_root bookkeeping
    /// anchor; path_lookup still walks the shared dentry tree.
    pub root: Spinlock<Option<Arc<crate::fs::dentry::Dentry>>>,
    /// Private copy of the mount table. Copy-on-write: modifications after
    /// CLONE_NEWNS only touch this Vec, never the parent's.
    pub mounts: Spinlock<Vec<MountEntry>>,
    /// sc98: the actual VfsMountInternal objects this namespace attached
    /// into the SHARED dentry tree after creation. Rux attaches every
    /// mount globally (there is one dentry tree), so without a per-ns
    /// list a dying private namespace would leave its mounts — and their
    /// VFS_STATE.mounts registry entries — attached forever. The OH
    /// appspawn child CLONE_NEWNS'es and makes ~50 sandbox binds; killed
    /// children (the launcher's LIFECYCLE_TIMEOUT restart loop) leaked
    /// them all, the registry grew into the thousands, and every later
    /// MS_REC bind cloned by scanning the whole registry (10-25 ms per
    /// mount) until NO spawn could finish inside appspawn's 3 s child
    /// watchdog. Linux unmounts a private namespace's mounts when its
    /// last task exits; Drop below restores exactly that contract.
    pub vfs_mounts: Spinlock<Vec<Arc<crate::fs::dentry::VfsMountInternal>>>,
    /// The ancestor namespaces' mount views, outermost (init) first, as
    /// `(ancestor inum, attach sequence up to which that ancestor's mounts
    /// were copied into this namespace's lineage)`. The reference gives a
    /// namespace its view by copying the parent's mount tree when the
    /// namespace is created (copy_mnt_ns: copy_tree of the old namespace's
    /// tree, then `q->mnt_ns = new_ns`), so a namespace sees the mounts
    /// it attached itself plus the mounts of each ancestor that existed
    /// when the next namespace down was created — never a sibling's.
    /// Rux attaches every namespace's mounts into one dentry tree, so the
    /// view is recorded instead of implied by list membership (see
    /// mount_in_current_view and VfsMountInternal::owner_ns). Only the
    /// init namespace has an empty chain.
    pub chain: Vec<(u64, u64)>,
}

impl Drop for MountNamespace {
    fn drop(&mut self) {
        // Last owner of this namespace is gone: detach every mount it
        // attached (Linux mntput-on-nsput). The init namespace is held
        // by a static Arc and never drops, so boot mounts are safe.
        let mounts: Vec<Arc<crate::fs::dentry::VfsMountInternal>> =
            core::mem::take(&mut *self.vfs_mounts.lock());
        for mnt in mounts.iter().rev() {
            crate::fs::vfs::vfs_umount_object(mnt);
        }
    }
}

impl MountNamespace {
    fn new(inum: u64, mounts: Vec<MountEntry>, chain: Vec<(u64, u64)>) -> Self {
        Self {
            inum,
            root: Spinlock::new(crate::fs::vfs::get_vfs_root()),
            mounts: Spinlock::new(mounts),
            vfs_mounts: Spinlock::new(Vec::new()),
            chain,
        }
    }

    /// The chain of a namespace created NOW whose parent view is `parent`
    /// (None = the init namespace): the parent's chain plus the parent
    /// itself, with the current attach sequence as the copy point.
    fn child_chain(parent: Option<&Arc<MountNamespace>>) -> Vec<(u64, u64)> {
        let upto = crate::fs::dentry::mount_seq_now();
        let parent = parent.cloned().unwrap_or_else(init_mnt_ns);
        let mut chain = parent.chain.clone();
        chain.push((parent.inum, upto));
        chain
    }
}

/// The mount namespace a mount attached by the CURRENT task belongs to
/// (struct mount::mnt_ns): None in the init namespace, otherwise the
/// namespace's inum. Never creates the init namespace.
pub fn current_mnt_ns_inum() -> Option<u64> {
    let ns = crate::sched::current().and_then(|t| t.ns_mount.clone())?;
    let is_init = INIT_MNT.lock().as_ref().map(|i| i.inum == ns.inum).unwrap_or(false);
    if is_init {
        None
    } else {
        Some(ns.inum)
    }
}

/// Is the mount `(owner_ns, seq)` part of the CURRENT task's view?
///
/// The reference gets this from list membership: a recursive bind clones
/// the mounts of the caller's namespace tree (do_loopback: check_mnt,
/// copy_tree walking mnt_mounts), and each mount belongs to exactly one
/// namespace. With Rux's single dentry tree the view is reconstructed:
/// own mounts always; an ancestor's mounts only up to the sequence copied
/// when the next namespace down was created; an unrelated namespace's
/// never.
pub fn mount_in_current_view(owner_ns: Option<u64>, seq: u64) -> bool {
    let ns = current_mnt_ns();
    let owner = match owner_ns {
        // Init-owned: init is chain[0] of every private namespace.
        None => {
            return match ns.chain.first() {
                Some((_, upto)) => seq <= *upto,
                None => true,
            };
        }
        Some(o) => o,
    };
    if ns.inum == owner {
        return true;
    }
    match ns.chain.iter().find(|(inum, _)| *inum == owner) {
        Some((_, upto)) => seq <= *upto,
        None => false,
    }
}

/// Is the mount attached by the namespace `owner` (None = the initial
/// namespace) hidden from the CURRENT task's view?
///
/// The reference keeps one mount list per namespace: a path walk crosses
/// the mounts of the walker's own namespace and of its ancestors', never
/// one of a namespace created inside the walker's (OH's appspawn sandbox
/// binds under /mnt/sandbox; a service's private /tmp). Rux attaches
/// every namespace's mounts into one dentry tree, so the test is made
/// where the walk takes a mountpoint's descriptor (Dentry::get_mount).
/// No lock is taken: a task of the initial namespace carries no
/// namespace, and the chain of a private one is fixed at its creation.
///
/// A mount of an ANCESTOR attached after the walker's namespace was
/// created stays visible. The reference would show it only when the
/// mount is propagated; Rux has no propagation and always showed it,
/// which is kept.
pub fn mount_attached_below(owner: Option<u64>) -> bool {
    let Some(owner) = owner else {
        return false;
    };
    match crate::sched::current().and_then(|t| t.ns_mount.as_ref()) {
        None => true,
        Some(ns) => ns.inum != owner && !ns.chain.iter().any(|(inum, _)| *inum == owner),
    }
}

/// sc98: record a freshly attached mount in the CURRENT namespace so its
/// Drop can detach it when the namespace dies (see MountNamespace::vfs_mounts).
pub fn ns_track_vfsmount(mnt: Arc<crate::fs::dentry::VfsMountInternal>) {
    let ns = current_mnt_ns();
    ns.vfs_mounts.lock().push(mnt);
}

/// True when the caller runs in the init (boot) mount namespace — mounts
/// made there must NOT pollute private namespaces' teardown lists (they
/// are tracked in the init ns, which never drops) and vice versa.
pub fn in_init_mnt_ns() -> bool {
    crate::sched::current()
        .and_then(|t| t.ns_mount.clone())
        .map(|ns| Arc::ptr_eq(&ns, &init_mnt_ns()))
        .unwrap_or(true)
}

// ============================================================================
// PID namespace — nested numbering
// ============================================================================

pub struct PidNamespace {
    /// nsfs inode number.
    pub inum: u64,
    /// Parent (enclosing) namespace; None for the init namespace.
    #[allow(dead_code)] // structural (level already derived at creation)
    pub parent: Option<Arc<PidNamespace>>,
    /// Depth below the init namespace (init == 0).
    pub level: u32,
    /// Last ns-local pid handed out.
    pub last_pid: AtomicU32,
}

impl PidNamespace {
    fn new(inum: u64, parent: Option<Arc<PidNamespace>>) -> Self {
        let level = parent.as_ref().map_or(0, |p| p.level + 1);
        Self {
            inum,
            parent,
            level,
            last_pid: AtomicU32::new(0),
        }
    }

    /// Allocate the next ns-local pid. Minimal: monotonic counter, wraps at
    /// pid_max. The first allocation in a fresh namespace yields 1 (the
    /// namespace init).
    pub fn alloc_local_pid(&self) -> u32 {
        loop {
            let cur = self.last_pid.load(Ordering::Relaxed);
            let next = if cur >= crate::process::pid::pid_max_live() - 1 {
                1
            } else {
                cur + 1
            };
            if self
                .last_pid
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return next;
            }
        }
    }
}

// ============================================================================
// Stub namespaces — net / ipc / user
// ============================================================================

/// Net namespace stub. Network devices and addresses are GLOBAL (shared by
/// every instance); creating one only yields a distinct /proc/[pid]/ns/net
/// identity for setns/open purposes.
pub struct NetNamespace {
    pub inum: u64,
}

/// IPC namespace stub. SysV IPC objects are global.
pub struct IpcNamespace {
    pub inum: u64,
}

/// A user namespace. The uid and gid maps are kept here and written once
/// through /proc/[pid]/uid_map and gid_map (process/idmap.rs, the
/// reference's map_write). What a task's credentials and a file's owner
/// mean in another namespace is not translated through them yet: a
/// task's ids are those of the initial namespace everywhere.
pub struct UserNamespace {
    pub inum: u64,
    pub parent: Option<Arc<UserNamespace>>,
    /// ns->owner and ns->group: the effective uid and gid of the task
    /// that made the namespace.
    pub owner: u32,
    pub group: u32,
    /// The maps, each written once; empty until then. The initial
    /// namespace maps every id to itself.
    pub uid_map: Spinlock<IdMap>,
    pub gid_map: Spinlock<IdMap>,
    /// USERNS_SETGROUPS_ALLOWED: inherited from the parent, and cleared
    /// for good by writing "deny" to /proc/[pid]/setgroups before the gid
    /// map exists.
    pub setgroups_allowed: AtomicBool,
    /// ns->parent_could_setfcap: the task that made the namespace held
    /// CAP_SETFCAP in the parent. Without it the namespace cannot be
    /// given the parent's uid 0 (verify_root_map).
    pub parent_could_setfcap: bool,
}

impl UserNamespace {
    /// create_user_ns: a child of `parent` (None is the initial
    /// namespace, whose map is every id to itself), owned by the task
    /// whose effective uid and gid are given.
    pub fn new(
        parent: Option<Arc<UserNamespace>>,
        owner: u32,
        group: u32,
        parent_could_setfcap: bool,
    ) -> Self {
        let (uid_map, gid_map, setgroups_allowed) = match &parent {
            None => (IdMap::full(), IdMap::full(), true),
            Some(p) => (
                IdMap::default(),
                IdMap::default(),
                p.setgroups_allowed.load(Ordering::Acquire),
            ),
        };
        Self {
            inum: alloc_ns_inum(),
            parent,
            owner,
            group,
            uid_map: Spinlock::new(uid_map),
            gid_map: Spinlock::new(gid_map),
            setgroups_allowed: AtomicBool::new(setgroups_allowed),
            parent_could_setfcap,
        }
    }
}

// ============================================================================
// Init namespaces (lazily created singletons)
// ============================================================================

/// nsfs-style inum allocator. High base avoids colliding with the procfs
/// pid-dir ino scheme (pid * 10000 + offset).
static NEXT_NS_INUM: AtomicU64 = AtomicU64::new(0xEA00_0001);

fn alloc_ns_inum() -> u64 {
    NEXT_NS_INUM.fetch_add(1, Ordering::Relaxed)
}

static INIT_UTS: Spinlock<Option<Arc<UtsNamespace>>> = Spinlock::new(None);
static INIT_MNT: Spinlock<Option<Arc<MountNamespace>>> = Spinlock::new(None);
static INIT_PID: Spinlock<Option<Arc<PidNamespace>>> = Spinlock::new(None);
static INIT_NET: Spinlock<Option<Arc<NetNamespace>>> = Spinlock::new(None);
static INIT_IPC: Spinlock<Option<Arc<IpcNamespace>>> = Spinlock::new(None);
static INIT_USER: Spinlock<Option<Arc<UserNamespace>>> = Spinlock::new(None);

/// The initial UTS namespace, seeded with hostname "rux".
pub fn init_uts_ns() -> Arc<UtsNamespace> {
    let mut guard = INIT_UTS.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(UtsNamespace::new(alloc_ns_inum()));
    ns.set_hostname(b"rux");
    *guard = Some(ns.clone());
    ns
}

/// The initial mount namespace; its table seeds from the boot-time global
/// registry (rootfs row included).
pub fn init_mnt_ns() -> Arc<MountNamespace> {
    let mut guard = INIT_MNT.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(MountNamespace::new(
        alloc_ns_inum(),
        boot_mount_entries(),
        Vec::new(),
    ));
    *guard = Some(ns.clone());
    ns
}

pub fn init_pid_ns() -> Arc<PidNamespace> {
    let mut guard = INIT_PID.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(PidNamespace::new(alloc_ns_inum(), None));
    *guard = Some(ns.clone());
    ns
}

pub fn init_net_ns() -> Arc<NetNamespace> {
    let mut guard = INIT_NET.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(NetNamespace {
        inum: alloc_ns_inum(),
    });
    *guard = Some(ns.clone());
    ns
}

pub fn init_ipc_ns() -> Arc<IpcNamespace> {
    let mut guard = INIT_IPC.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(IpcNamespace {
        inum: alloc_ns_inum(),
    });
    *guard = Some(ns.clone());
    ns
}

pub fn init_user_ns() -> Arc<UserNamespace> {
    let mut guard = INIT_USER.lock();
    if let Some(ns) = guard.as_ref() {
        return ns.clone();
    }
    let ns = Arc::new(UserNamespace::new(None, 0, 0, false));
    *guard = Some(ns.clone());
    ns
}

/// True when `ns` IS the init pid namespace (identity translation zone).
pub fn is_init_pid_ns(ns: &Arc<PidNamespace>) -> bool {
    Arc::ptr_eq(ns, &init_pid_ns())
}

/// The pid of `task` as seen from `ns`: its own-ns pid (chain tip),
/// an intermediate upid-chain entry, or None when the task has no pid
/// in that namespace (reference task_pid_nr_ns — an ancestor-ns task
/// is INVISIBLE in a descendant ns). The init-ns view is the global
/// pid and is handled by the callers (they see `None` slot == init).
fn upid_in_ns(task: &Task, ns: &Arc<PidNamespace>) -> Option<u32> {
    if let Some(own) = task.ns_pid.as_ref() {
        if Arc::ptr_eq(own, ns) {
            return Some(task.ns_local_pid);
        }
    }
    for (a, nr) in &task.ns_upids {
        if Arc::ptr_eq(a, ns) {
            return Some(*nr);
        }
    }
    None
}

/// Reverse of [`translate_sender_pid_ns`]: resolve a pid NUMBER written
/// by a caller living in `caller_ns` (e.g. fcntl F_SETOWN's argument) to
/// the GLOBAL pid of the task it names. None when no task matches —
/// callers map that to ESRCH-style failure.
pub fn resolve_local_pid_to_global(local: u32, caller_ns: Option<&Arc<PidNamespace>>) -> Option<u32> {
    match caller_ns {
        None => {
            let t = crate::process::find_task_by_pid(local)?;
            Some(t.pid())
        }
        Some(ns) => {
            let mut found = None;
            crate::process::pid_hash::pid_hash_for_each_task(|t| {
                if found.is_none() && upid_in_ns(t, ns) == Some(local) {
                    found = Some(t.pid());
                }
            });
            found
        }
    }
}

/// Translate a sender's GLOBAL pid into the pid the RECEIVER sees:
/// the sender's pid inside `receiver_ns`, or 0 when the sender has no
/// pid there (reference task_pid_nr_ns — the pid the signal's siginfo
/// must carry). Views: same ns → the own-ns pid; an ANCESTOR ns → the
/// upid-chain entry that ns assigned the sender (init ns → the global
/// pid); anything else (descendant or sibling ns) → 0 — the task is
/// invisible there.
pub fn translate_sender_pid_ns(sender_global_pid: u32, receiver_ns: Option<&Arc<PidNamespace>>) -> u32 {
    // TaskRef owns the pin (lookup_pinned/task_put paired in Drop), so
    // the sender Task stays alive across the call.
    let Some(sender) = crate::process::task_ref::TaskRef::lookup(sender_global_pid) else {
        return sender_global_pid;
    };
    match receiver_ns {
        // Init-ns receiver (None slot): every task's init view is
        // its global pid.
        None => sender.pid(),
        Some(r) if is_init_pid_ns(r) => sender.pid(),
        Some(r) => upid_in_ns(&sender, r).unwrap_or(0),
    }
}

// ============================================================================
// Current-task accessors (None slot == initial namespace)
// ============================================================================

use crate::process::task::Task;

pub fn current_uts_ns() -> Arc<UtsNamespace> {
    crate::sched::current()
        .and_then(|t| t.ns_uts.clone())
        .unwrap_or_else(init_uts_ns)
}

pub fn current_mnt_ns() -> Arc<MountNamespace> {
    crate::sched::current()
        .and_then(|t| t.ns_mount.clone())
        .unwrap_or_else(init_mnt_ns)
}

/// Pid namespace of the current task (never None).
pub fn current_pid_ns() -> Arc<PidNamespace> {
    crate::sched::current()
        .and_then(|t| t.ns_pid.clone())
        .unwrap_or_else(init_pid_ns)
}

#[allow(dead_code)] // public API surface for upcoming net/ipc/user routing
pub fn current_net_ns() -> Arc<NetNamespace> {
    crate::sched::current()
        .and_then(|t| t.ns_net.clone())
        .unwrap_or_else(init_net_ns)
}

#[allow(dead_code)] // public API surface for upcoming net/ipc/user routing
pub fn current_ipc_ns() -> Arc<IpcNamespace> {
    crate::sched::current()
        .and_then(|t| t.ns_ipc.clone())
        .unwrap_or_else(init_ipc_ns)
}

#[allow(dead_code)] // public API surface for upcoming net/ipc/user routing
pub fn current_user_ns() -> Arc<UserNamespace> {
    crate::sched::current()
        .map(|t| task_user_ns(t))
        .unwrap_or_else(init_user_ns)
}

/// The user namespace a task is in (the initial one for a task that never
/// left it).
pub fn task_user_ns(task: &crate::process::task::Task) -> Arc<UserNamespace> {
    task.ns_user.clone().unwrap_or_else(init_user_ns)
}

// ============================================================================
// Mount-table bookkeeping (fs::mount routes here)
// ============================================================================

/// Boot-time seed for the initial mount namespace (the hardcoded rootfs row
/// plus anything registered before the first ns access).
fn boot_mount_entries() -> Vec<MountEntry> {
    // Read the legacy global registry (populated by do_mount at boot) and
    // stamp each row with a permanent id.
    crate::fs::mount::get_global_mounts()
        .into_iter()
        .map(|(d, m, f, fl)| MountEntry {
            mount_id: alloc_mount_id(),
            device: d,
            mount_point: m,
            fs_type: f,
            flags: fl,
        })
        .collect()
}

/// Register a mount in the CURRENT mount namespace (fs::mount::register_mount
/// routes here). Re-mounting over an existing mountpoint replaces the row.
pub fn ns_register_mount(device: &str, mount_point: &str, fs_type: &str, flags: &str) {
    let ns = current_mnt_ns();
    let mut table = ns.mounts.lock();
    // Same-mountpoint re-registration (remount flag refresh, row
    // relocation) keeps the row's id — Linux remount keeps mnt_id.
    let existing_id = table
        .iter()
        .find(|e| e.mount_point == mount_point)
        .map(|e| e.mount_id);
    table.retain(|e| e.mount_point != mount_point);
    let mount_id = existing_id.unwrap_or_else(alloc_mount_id);
    table.push(MountEntry {
        mount_id,
        device: String::from(device),
        mount_point: String::from(mount_point),
        fs_type: String::from(fs_type),
        flags: String::from(flags),
    });
}

/// Drop a mount row from the current namespace (umount bookkeeping).
pub fn ns_unregister_mount(mount_point: &str) {
    let ns = current_mnt_ns();
    let mut table = ns.mounts.lock();
    table.retain(|e| e.mount_point != mount_point);
}

/// Snapshot of the current namespace's mount table.
pub fn ns_get_mounts() -> Vec<MountEntry> {
    current_mnt_ns().mounts.lock().clone()
}

/// True when `path` is a mountpoint of the current mount namespace.
pub fn ns_is_mountpoint(path: &str) -> bool {
    let norm = crate::fs::path::path_normalize(path);
    let ns = current_mnt_ns();
    let table = ns.mounts.lock();
    table.iter().any(|e| e.mount_point == norm)
}

// ============================================================================
// PID translation (vpids)
// ============================================================================

/// Pid namespace that NEW children of `task` land in (honors a previous
/// unshare(CLONE_NEWPID) / setns(pid_ns_fd)).
pub fn task_pid_ns_for_children(task: &Task) -> Arc<PidNamespace> {
    task.ns_pid_for_children
        .clone()
        .or_else(|| task.ns_pid.clone())
        .unwrap_or_else(init_pid_ns)
}

/// Translate a caller-namespace pid into the global pid of its thread-group
/// LEADER. Identity in the init namespace. None when no live leader matches
/// (the caller's namespace cannot see that pid).
pub fn resolve_vpid(local: u32) -> Option<u32> {
    let ns = current_pid_ns();
    if is_init_pid_ns(&ns) {
        return Some(local);
    }
    let mut found: Option<u32> = None;
    // SAFETY: callback receives hash-table task pointers; we only read
    // pid/ns fields that are immutable after fork-enqueue.
    {
        crate::process::pid_hash::pid_hash_for_each_task(|task| {
            if found.is_some() {
                return;
            }
            if upid_in_ns(task, &ns) == Some(local) && task.pid() == task.tgid() {
                found = Some(task.pid());
            }
        });
    }
    found
}

/// Translate a caller-namespace TID into the global tid — the THREAD-level
/// variant of resolve_vpid (any task in the caller's namespace matches, not
/// just thread-group leaders). This is the reference's find_vpid(pid) as
/// used by do_tgkill/do_send_specific: tgkill(2) takes caller-ns numbers
/// (musl raise() passes getpid()/gettid() results, which are ns-local), so
/// resolving them globally misfires inside a pid namespace.
pub fn resolve_vtid(local: u32) -> Option<u32> {
    let ns = current_pid_ns();
    if is_init_pid_ns(&ns) {
        return Some(local);
    }
    let mut found: Option<u32> = None;
    // SAFETY: callback receives hash-table task pointers; we only read
    // pid/ns fields that are immutable after fork-enqueue.
    {
        crate::process::pid_hash::pid_hash_for_each_task(|task| {
            if found.is_some() {
                return;
            }
            if upid_in_ns(task, &ns) == Some(local) {
                found = Some(task.pid());
            }
        });
    }
    found
}

/// Global pid of a task as seen from the CURRENT task's pid namespace.
/// Same-ns and ancestor-ns views resolve through the own-ns pid / upid
/// chain; the init-ns view is the global pid; a task has NO pid in a
/// descendant or sibling ns (0), per reference task_pid_nr_ns.
#[allow(dead_code)] // public API surface for upcoming net/ipc/user routing
pub fn task_vpid(task: &Task) -> u32 {
    let ns = current_pid_ns();
    if is_init_pid_ns(&ns) {
        return task.pid();
    }
    upid_in_ns(task, &ns).unwrap_or(0)
}

/// True when two tasks share a pid namespace (both None == init ns).
pub fn task_same_pid_ns(a: &Task, b: &Task) -> bool {
    match (a.ns_pid.as_ref(), b.ns_pid.as_ref()) {
        (None, None) => true,
        (Some(x), Some(y)) => Arc::ptr_eq(x, y),
        _ => false,
    }
}

/// wait4(2) reporting: a reaped child's pid as seen from the caller's pid
/// namespace. Falls back to the global pid when the task already left the
/// hash (late translation) or lives in another namespace.
pub fn wait_vpid(global_pid: u32) -> u32 {
    let ns = current_pid_ns();
    if is_init_pid_ns(&ns) {
        return global_pid;
    }
    match crate::process::find_task_by_pid(global_pid) {
        Some(t) => upid_in_ns(&t, &ns).unwrap_or(global_pid),
        None => global_pid,
    }
}

// ============================================================================
// fork / unshare / setns
// ============================================================================

/// Capability gate for namespace creation (Linux copy_namespaces in
/// kernel/fork.c): only the act of CREATING a namespace is gated. A request
/// without any CLONE_NEW* bit (a plain fork/clone that shares the parent's
/// namespaces) passes unconditionally. CLONE_NEWUSER is exempt: an
/// unprivileged user may create a user namespace (the new userns then owns
/// the process, where it holds all capabilities).
///
/// The old condition inverted this: it demanded CAP_SYS_ADMIN whenever
/// CLONE_NEWUSER was ABSENT — i.e. for every plain fork — so any process
/// that had dropped privileges (setuid04 after setuid(nobody)) got EPERM
/// from fork().
fn check_ns_capability(flags: u64) -> Result<(), i32> {
    // Bits (other than CLONE_NEWUSER) that would create a new namespace.
    let gated = flags & !CLONE_NEWUSER;
    if gated == 0 {
        return Ok(());
    }
    if !crate::security::capable(crate::security::CAP_SYS_ADMIN) {
        return Err(-1); // EPERM
    }
    Ok(())
}

/// Namespace half of copy_process: the child either shares the parent's
/// namespace objects (plain Arc clone — fork default) or gets fresh ones
/// for every CLONE_NEW* bit. `child` is not yet runnable.
pub fn copy_namespaces(parent: &Task, child: &mut Task, flags: u64) -> Result<(), i32> {
    check_ns_capability(flags & CLONE_NEWMASK)?;

    // --- UTS ---
    if flags & CLONE_NEWUTS != 0 {
        let ns = Arc::new(UtsNamespace::new(alloc_ns_inum()));
        // Linux copy_utsname: the child starts with a COPY of the parent's
        // names, then diverges.
        let (hn, dn) = match parent.ns_uts.as_ref() {
            Some(p) => (p.get_hostname(), p.get_domainname()),
            None => (
                init_uts_ns().get_hostname(),
                init_uts_ns().get_domainname(),
            ),
        };
        ns.set_hostname(&hn);
        ns.set_domainname(&dn);
        child.ns_uts = Some(ns);
    } else {
        child.ns_uts = parent.ns_uts.clone();
    }

    // --- mount ---
    if flags & CLONE_NEWNS != 0 {
        let table = match parent.ns_mount.as_ref() {
            Some(p) => p.mounts.lock().clone(),
            None => init_mnt_ns().mounts.lock().clone(),
        };
        let ns = Arc::new(MountNamespace::new(
            alloc_ns_inum(),
            table,
            MountNamespace::child_chain(parent.ns_mount.as_ref()),
        ));
        // Inherit the parent's pivot anchor: CLONE_NEWNS inside a pivoted
        // ns keeps the same view (the copy sees the same ns root).
        if let Some(p) = parent.ns_mount.as_ref() {
            *ns.root.lock() = p.root.lock().clone();
        }
        child.ns_mount = Some(ns);
    } else {
        child.ns_mount = parent.ns_mount.clone();
    }

    // --- pid ---
    let parent_ns = parent.ns_pid.clone().unwrap_or_else(init_pid_ns);
    if flags & CLONE_NEWPID != 0 {
        let ns = Arc::new(PidNamespace::new(alloc_ns_inum(), Some(parent_ns)));
        child.ns_pid = Some(ns.clone());
        // The namespace init: first local pid is 1.
        child.ns_local_pid = ns.alloc_local_pid();
        // Reference alloc_pid: the task also gets a number in EVERY
        // ancestor namespace. The init-ns number is the global pid
        // (root view, by construction); intermediate levels go on the
        // upid chain. Without the chain, a depth-2 task's clone(2)
        // return (creator-ns view) and its wait/kill lookups mismatched
        // — the kselftest memfd nested-sysctl child aborted with ECHILD
        // (waitpid on its own just-spawned child).
        let mut ancestor = ns.parent.clone();
        while let Some(ans) = ancestor {
            if is_init_pid_ns(&ans) {
                break;
            }
            child.ns_upids.push((ans.clone(), ans.alloc_local_pid()));
            ancestor = ans.parent.clone();
        }
    } else {
        // Children land where the parent's ns_pid_for_children points
        // (unshare(CLONE_NEWPID) / setns(pid_ns_fd) semantics).
        let target = task_pid_ns_for_children(parent);
        if is_init_pid_ns(&target) {
            child.ns_pid = None; // slot None == initial namespace
            child.ns_local_pid = child.pid(); // identity in the init ns
        } else {
            child.ns_pid = Some(target.clone());
            child.ns_local_pid = target.alloc_local_pid();
            // Same upid-chain build: the ancestors between the target
            // ns and init each assign the child a number.
            let mut ancestor = target.parent.clone();
            while let Some(ans) = ancestor {
                if is_init_pid_ns(&ans) {
                    break;
                }
                child.ns_upids.push((ans.clone(), ans.alloc_local_pid()));
                ancestor = ans.parent.clone();
            }
        }
    }

    // --- stubs ---
    if flags & CLONE_NEWNET != 0 {
        child.ns_net = Some(Arc::new(NetNamespace {
            inum: alloc_ns_inum(),
        }));
    } else {
        child.ns_net = parent.ns_net.clone();
    }
    if flags & CLONE_NEWIPC != 0 {
        child.ns_ipc = Some(Arc::new(IpcNamespace {
            inum: alloc_ns_inum(),
        }));
    } else {
        child.ns_ipc = parent.ns_ipc.clone();
    }
    if flags & CLONE_NEWUSER != 0 {
        // create_user_ns: the new namespace is owned by the creating task,
        // and remembers whether that task could set file capabilities in
        // the parent.
        let cred = parent.cred();
        child.ns_user = Some(Arc::new(UserNamespace::new(
            Some(task_user_ns(parent)),
            cred.euid,
            cred.egid,
            cred.cap_effective.has(crate::security::CAP_SETFCAP),
        )));
    } else {
        child.ns_user = parent.ns_user.clone();
    }

    Ok(())
}

/// unshare(2) namespace half: give the CALLING task fresh namespaces for
/// every CLONE_NEW* bit. CLONE_NEWPID only switches the children target
/// (Linux: the caller keeps its own pids).
pub fn unshare_namespaces(flags: u64) -> Result<(), i32> {
    let nsflags = flags & CLONE_NEWMASK;
    if nsflags == 0 {
        return Ok(());
    }
    check_ns_capability(nsflags)?;

    let Some(task) = crate::sched::current() else {
        return Err(-1); // EPERM
    };

    // We are mutating the current task's own ns slots; no other CPU
    // holds a reference through them concurrently (fork takes the
    // parent's slots under the same task context).
    {
        if nsflags & CLONE_NEWUTS != 0 {
            let old = task_uts_of(task);
            let ns = Arc::new(UtsNamespace::new(alloc_ns_inum()));
            ns.set_hostname(&old.get_hostname());
            ns.set_domainname(&old.get_domainname());
            task.ns_uts = Some(ns);
        }
        if nsflags & CLONE_NEWNS != 0 {
            let table = task_mnt_table_of(task);
            let old_root = task
                .ns_mount
                .as_ref()
                .map(|p| p.root.lock().clone())
                .unwrap_or_else(|| crate::fs::vfs::get_vfs_root());
            let ns = Arc::new(MountNamespace::new(
                alloc_ns_inum(),
                table,
                MountNamespace::child_chain(task.ns_mount.as_ref()),
            ));
            // Inherit the previous ns's pivot anchor (see the clone site).
            *ns.root.lock() = old_root;
            task.ns_mount = Some(ns);
        }
        if nsflags & CLONE_NEWPID != 0 {
            // The caller itself stays where it is; only future children are
            // created inside the new namespace.
            let cur = task
                .ns_pid
                .clone()
                .unwrap_or_else(init_pid_ns);
            task.ns_pid_for_children = Some(Arc::new(PidNamespace::new(
                alloc_ns_inum(),
                Some(cur),
            )));
        }
        if nsflags & CLONE_NEWNET != 0 {
            task.ns_net = Some(Arc::new(NetNamespace {
                inum: alloc_ns_inum(),
            }));
        }
        if nsflags & CLONE_NEWIPC != 0 {
            task.ns_ipc = Some(Arc::new(IpcNamespace {
                inum: alloc_ns_inum(),
            }));
        }
        if nsflags & CLONE_NEWUSER != 0 {
            // create_user_ns, as in copy_namespaces.
            let (euid, egid, could_setfcap) = {
                let cred = task.cred();
                (
                    cred.euid,
                    cred.egid,
                    cred.cap_effective.has(crate::security::CAP_SETFCAP),
                )
            };
            task.ns_user = Some(Arc::new(UserNamespace::new(
                Some(task_user_ns(task)),
                euid,
                egid,
                could_setfcap,
            )));
        }
    }
    Ok(())
}

/// The current task's (or the init) UTS namespace.
fn task_uts_of(task: &Task) -> Arc<UtsNamespace> {
    task.ns_uts.clone().unwrap_or_else(init_uts_ns)
}

/// The current task's (or the init) mount table snapshot.
fn task_mnt_table_of(task: &Task) -> Vec<MountEntry> {
    match task.ns_mount.as_ref() {
        Some(a) => a.mounts.lock().clone(),
        None => init_mnt_ns().mounts.lock().clone(),
    }
}

// ============================================================================
// Namespace kinds + /proc/[pid]/ns symlinks + ns fds (setns targets)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NsKind {
    Uts,
    Mnt,
    Pid,
    Net,
    Ipc,
    User,
}

impl NsKind {
    /// /proc/[pid]/ns entry name.
    pub fn name(&self) -> &'static str {
        match self {
            NsKind::Uts => "uts",
            NsKind::Mnt => "mnt",
            NsKind::Pid => "pid",
            NsKind::Net => "net",
            NsKind::Ipc => "ipc",
            NsKind::User => "user",
        }
    }

    pub fn from_name(name: &[u8]) -> Option<NsKind> {
        match name {
            b"uts" => Some(NsKind::Uts),
            b"mnt" => Some(NsKind::Mnt),
            b"pid" => Some(NsKind::Pid),
            b"net" => Some(NsKind::Net),
            b"ipc" => Some(NsKind::Ipc),
            b"user" => Some(NsKind::User),
            _ => None,
        }
    }

    /// Corresponding CLONE_NEW* bit (setns nstype check).
    pub fn clone_flag(&self) -> u64 {
        match self {
            NsKind::Uts => CLONE_NEWUTS,
            NsKind::Mnt => CLONE_NEWNS,
            NsKind::Pid => CLONE_NEWPID,
            NsKind::Net => CLONE_NEWNET,
            NsKind::Ipc => CLONE_NEWIPC,
            NsKind::User => CLONE_NEWUSER,
        }
    }

    /// All kinds (readdir order for /proc/[pid]/ns).
    pub const ALL: [NsKind; 6] = [
        NsKind::Mnt,
        NsKind::Uts,
        NsKind::Pid,
        NsKind::Net,
        NsKind::Ipc,
        NsKind::User,
    ];

    /// Stable index (procfs ino encoding for /proc/[pid]/ns/<kind>).
    pub fn index(&self) -> u64 {
        match self {
            NsKind::Mnt => 0,
            NsKind::Uts => 1,
            NsKind::Pid => 2,
            NsKind::Net => 3,
            NsKind::Ipc => 4,
            NsKind::User => 5,
        }
    }

    /// Reverse of `index`.
    pub fn from_index(i: u64) -> Option<NsKind> {
        match i {
            0 => Some(NsKind::Mnt),
            1 => Some(NsKind::Uts),
            2 => Some(NsKind::Pid),
            3 => Some(NsKind::Net),
            4 => Some(NsKind::Ipc),
            5 => Some(NsKind::User),
            _ => None,
        }
    }
}

/// Namespace handle kept alive for open ns fds.
#[derive(Clone)]
pub enum NsRef {
    Uts(Arc<UtsNamespace>),
    Mnt(Arc<MountNamespace>),
    Pid(Arc<PidNamespace>),
    Net(Arc<NetNamespace>),
    Ipc(Arc<IpcNamespace>),
    User(Arc<UserNamespace>),
}

impl NsRef {
    pub fn kind(&self) -> NsKind {
        match self {
            NsRef::Uts(_) => NsKind::Uts,
            NsRef::Mnt(_) => NsKind::Mnt,
            NsRef::Pid(_) => NsKind::Pid,
            NsRef::Net(_) => NsKind::Net,
            NsRef::Ipc(_) => NsKind::Ipc,
            NsRef::User(_) => NsKind::User,
        }
    }

    pub fn inum(&self) -> u64 {
        match self {
            NsRef::Uts(a) => a.inum,
            NsRef::Mnt(a) => a.inum,
            NsRef::Pid(a) => a.inum,
            NsRef::Net(a) => a.inum,
            NsRef::Ipc(a) => a.inum,
            NsRef::User(a) => a.inum,
        }
    }
}

/// Open-ns-fd registry: nsfs inum → handle. Entries keep the namespace
/// alive while any fd references it (bounded by distinct-ns count).
static NS_FD_TABLE: Spinlock<Vec<(u64, NsRef)>> = Spinlock::new(Vec::new());

fn ns_fd_register(handle: NsRef) {
    let inum = handle.inum();
    let mut table = NS_FD_TABLE.lock();
    if !table.iter().any(|(i, _)| *i == inum) {
        table.push((inum, handle));
    }
}

fn ns_fd_lookup(inum: u64) -> Option<NsRef> {
    let table = NS_FD_TABLE.lock();
    table
        .iter()
        .find(|(i, _)| *i == inum)
        .map(|(_, h)| h.clone())
}

/// The namespace handle of `pid`'s `kind` slot (falls back to the init
/// namespace for tasks whose slot is None).
pub fn task_ns_handle(task: &Task, kind: NsKind) -> NsRef {
    match kind {
        NsKind::Uts => NsRef::Uts(task.ns_uts.clone().unwrap_or_else(init_uts_ns)),
        NsKind::Mnt => NsRef::Mnt(task.ns_mount.clone().unwrap_or_else(init_mnt_ns)),
        NsKind::Pid => NsRef::Pid(task.ns_pid.clone().unwrap_or_else(init_pid_ns)),
        NsKind::Net => NsRef::Net(task.ns_net.clone().unwrap_or_else(init_net_ns)),
        NsKind::Ipc => NsRef::Ipc(task.ns_ipc.clone().unwrap_or_else(init_ipc_ns)),
        NsKind::User => NsRef::User(task.ns_user.clone().unwrap_or_else(init_user_ns)),
    }
}

/// readlink(2) target for /proc/[pid]/ns/<kind>: "<kind>:[<inum>]".
pub fn ns_link_target(pid: u32, kind: NsKind) -> Vec<u8> {
    let handle = match crate::process::find_task_by_pid(pid) {
        Some(t) => task_ns_handle(t, kind),
        None => return alloc::format!("{}:[{}]", kind.name(), fallback_inum(kind)).into_bytes(),
    };
    alloc::format!("{}:[{}]", kind.name(), handle.inum()).into_bytes()
}

/// Init-namespace inum for a dead task's ns link.
fn fallback_inum(kind: NsKind) -> u64 {
    task_ns_handle_init(kind).inum()
}

fn task_ns_handle_init(kind: NsKind) -> NsRef {
    match kind {
        NsKind::Uts => NsRef::Uts(init_uts_ns()),
        NsKind::Mnt => NsRef::Mnt(init_mnt_ns()),
        NsKind::Pid => NsRef::Pid(init_pid_ns()),
        NsKind::Net => NsRef::Net(init_net_ns()),
        NsKind::Ipc => NsRef::Ipc(init_ipc_ns()),
        NsKind::User => NsRef::User(init_user_ns()),
    }
}

/// nsfs file read payload (Linux /proc/<pid>/ns/<kind> read): "<kind>:[<inum>]\n".
fn ns_file_content(handle: &NsRef) -> Vec<u8> {
    let mut out = alloc::format!("{}:[{}]", handle.kind().name(), handle.inum()).into_bytes();
    out.push(b'\n');
    out
}

/// Open a namespace fd for (pid, kind) — the /proc/[pid]/ns/<kind> magic
/// link target. Returns an fd whose inode ino is the ns inum and whose
/// read() returns "<kind>:[<inum>]\n".
pub fn open_ns_file(pid: u32, kind: NsKind, flags: u32) -> Result<usize, i32> {
    let file = build_ns_file(pid, kind, flags)?;
    // (unsafe-slim r3) get_file_fd_install is safe (un-signed, verified).
    crate::fs::file::get_file_fd_install(file)
        .ok_or(crate::errno::Errno::TooManyOpenFiles.as_neg_i32())
}

/// Build the ns descriptor File for (pid, kind) without installing an fd
/// (the generic VFS open path — file_open on a resolved ns magic link —
/// installs it into the caller's table itself).
pub fn build_ns_file(
    pid: u32,
    kind: NsKind,
    flags: u32,
) -> Result<Arc<crate::fs::File>, i32> {
    let handle = crate::process::find_task_by_pid(pid)
        .map(|t| task_ns_handle(t, kind))
        .ok_or(crate::errno::Errno::NoSuchProcess.as_neg_i32())?;

    let content = alloc::boxed::Box::new(NsFileContent {
        data: ns_file_content(&handle),
    });

    // Static FileOps; ownership of the boxed content moves to the File
    // via set_private_data and is reclaimed in ns_file_close (the
    // framework edge pair file_private_data_ref/_take_boxed,
    // INV-PROC-NSFILE-1/2).
    let file = Arc::new(crate::fs::File::new(crate::fs::FileFlags::new(flags)));
    file.set_ops(&NS_FILE_OPS);
    file.set_private_data(alloc::boxed::Box::into_raw(content) as *mut u8);

    let mut inode = crate::fs::inode::Inode::new(
        handle.inum(),
        crate::fs::inode::InodeMode::new(
            crate::fs::inode::InodeMode::S_IFREG | 0o444,
        ),
    );
    inode.fs_id = crate::fs::inode::FS_ID_PROCFS;
    file.set_inode(Arc::new(inode));

    // Keep the namespace alive for the fd's lifetime.
    ns_fd_register(handle);

    Ok(file)
}

struct NsFileContent {
    data: Vec<u8>,
}

fn ns_file_read(file: &crate::fs::File, buf: &mut [u8]) -> isize {
    // private_data is the NsFileContent installed by open_ns_file.
    match super::edges::file_private_data_ref::<NsFileContent>(file) {
        Some(content) => {
            let offset = file.get_pos() as usize;
            let available = content.data.len().saturating_sub(offset);
            let to_read = buf.len().min(available);
            if to_read > 0 {
                buf[..to_read].copy_from_slice(&content.data[offset..offset + to_read]);
                file.set_pos((offset + to_read) as u64);
                to_read as isize
            } else {
                0
            }
        }
        None => -9, // EBADF
    }
}

fn ns_file_close(file: &crate::fs::File) -> i32 {
    // The exactly-once reclaim of the constructor's Box (see ns_file_read).
    drop(super::edges::file_private_data_take_boxed::<NsFileContent>(file));
    0
}

pub(crate) static NS_FILE_OPS: crate::fs::FileOps = crate::fs::FileOps::builder()
    .read(ns_file_read)
    .close(ns_file_close)
    .build();

/// D-6 shape-test accessor: expose the private table to the unit-test
/// group `fileops-caps` without widening the runtime API.
/// Intercept /proc/[pid]/ns/<kind> opens from sys_openat. Returns
/// Some(fd-or-negative-errno) when the path matched.
pub fn try_open_ns_path(path: &str, flags: u32) -> Option<i64> {
    // (perf-syscall lane) prefix gate before the parts Vec — this runs on
    // EVERY openat (called from sys_openat's shortcut chain).
    if !path.starts_with("/proc") {
        return None;
    }
    let parts: Vec<&str> = path
        .trim_end_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() != 4 || parts[0] != "proc" || parts[2] != "ns" {
        return None;
    }
    let pid: u32 = if parts[1] == "self" {
        crate::process::current_pid()
    } else {
        match parts[1].parse::<u32>() {
            Ok(p) => p,
            Err(_) => return None,
        }
    };
    let kind = NsKind::from_name(parts[3].as_bytes())?;
    Some(match open_ns_file(pid, kind, flags) {
        Ok(fd) => fd as i64,
        Err(e) => e as i64,
    })
}

// ============================================================================
// setns(2)
// ============================================================================

/// setns(fd, nstype): reassociate the calling thread with the namespace
/// referenced by an ns fd (opened from /proc/[pid]/ns/<kind>).
///
/// PID namespaces follow Linux: the change only affects future children
/// (ns_pid_for_children). Joining a user namespace is accepted but the
/// mapping stays identity (stub).
pub fn setns(fd: i32, nstype: u64) -> Result<(), i32> {
    if fd < 0 {
        return Err(crate::errno::Errno::BadFileNumber.as_neg_i32());
    }
    if !crate::security::capable(crate::security::CAP_SYS_ADMIN) {
        return Err(crate::errno::Errno::OperationNotPermitted.as_neg_i32());
    }

    // fd validated non-negative; get_file_fd returns an Arc clone.
    let file = crate::fs::get_file_fd(fd as usize)
        .ok_or(crate::errno::Errno::BadFileNumber.as_neg_i32())?;

    // The write-once inode cell has a safe read accessor (get_inode).
    let ino = file
        .get_inode()
        .map(|i| i.ino)
        .ok_or(crate::errno::Errno::BadFileNumber.as_neg_i32())?;

    let handle = ns_fd_lookup(ino)
        .ok_or(crate::errno::Errno::InvalidArgument.as_neg_i32())?;

    // nstype check: when nonzero it must name the fd's kind.
    if nstype != 0 && nstype != handle.kind().clone_flag() {
        return Err(crate::errno::Errno::BadFileNumber.as_neg_i32());
    }

    let Some(task) = crate::sched::current() else {
        return Err(crate::errno::Errno::OperationNotPermitted.as_neg_i32());
    };

    // current() yields &mut Task: ns slot writes need no unsafe.
    match handle {
        NsRef::Uts(ns) => task.ns_uts = Some(ns),
        NsRef::Mnt(ns) => {
            task.ns_mount = Some(ns.clone());
            reanchor_root_for_mnt_ns(task, &ns);
        }
        NsRef::Net(ns) => task.ns_net = Some(ns),
        NsRef::Ipc(ns) => task.ns_ipc = Some(ns),
        NsRef::User(ns) => task.ns_user = Some(ns),
        NsRef::Pid(ns) => {
            // Cannot renumber ourselves: only future children enter.
            task.ns_pid_for_children = Some(ns);
        }
    }
    Ok(())
}

/// setns(CLONE_NEWNS): the caller's root AND working directory become the
/// target namespace's root.
///
/// Reference mntns_install(): once the new namespace is installed the
/// caller's fs_struct gets the namespace root as both pwd and root
/// (`set_fs_pwd(fs, &root); set_fs_root(fs, &root);`), whatever they were
/// before. A chroot or pivot_root jail does not survive a setns, and
/// neither does a cwd that lies inside a sandbox skeleton: OH init builds
/// each sandbox in a private namespace (chdir(rootPath), pivot_root,
/// umount2(".", MNT_DETACH)) and returns to the default namespace with
/// setns. The cwd must come back to "/" with it, because every service
/// init forks afterwards inherits it, and a default-namespace service
/// that resolves a relative path against the skeleton directory sees
/// none of the sandbox's binds (appspawn's
/// opendir("system/lib64/extensionability") failed with ENOENT, so no
/// extension ability could be loaded).
///
/// Rux has one global dentry tree, so the namespace root is the pivot
/// target dentry recorded by sys_pivot_root (a dentry distinct from the
/// global root ⇔ this namespace was pivoted); an unpivoted namespace has
/// the global root. The cwd is recorded WITH its dentry so that relative
/// lookups start at the namespace root.
fn reanchor_root_for_mnt_ns(task: &mut Task, ns: &Arc<MountNamespace>) {
    let Some(fs) = task.fs_arc() else { return };
    let was_pivoted = fs.root_is_pivot();
    let root_moves = |to: &Arc<crate::fs::dentry::Dentry>| {
        fs.root_dentry()
            .map_or(true, |rd| !Arc::ptr_eq(&rd, to))
    };
    let global_root = crate::fs::vfs::get_vfs_root();
    let ns_root = ns
        .root
        .lock()
        .clone()
        .or_else(|| global_root.clone());
    let Some(ns_root) = ns_root else { return };

    let is_global = global_root
        .as_ref()
        .map_or(false, |g| Arc::ptr_eq(g, &ns_root));
    if is_global {
        // The namespace root is the global root: the plain unjailed state
        // (no root dentry recorded, so lookups keep their fast path).
        let moves = root_moves(global_root.as_ref().unwrap());
        fs.set_root(b"/");
        fs.set_cwd(b"/");
        fs.set_root_is_pivot(false);
        if was_pivoted && moves {
            crate::pr_info!(
                "setns-mnt: pid {} pivoted root reset to '/' (default ns)",
                task.pid()
            );
        }
        return;
    }
    let moves = root_moves(&ns_root);
    let path = ns_root.build_path();
    fs.set_root_with_dentry(path.as_bytes(), Some(ns_root.clone()));
    fs.set_root_is_pivot(true);
    fs.set_cwd_with_dentry(path.as_bytes(), Some(ns_root));
    if moves {
        crate::pr_info!(
            "setns-mnt: pid {} re-anchored into pivoted ns root '{}'",
            task.pid(),
            path
        );
    }
}
