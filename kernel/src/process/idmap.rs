//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The uid and gid maps of a user namespace (user_namespaces(7)); the
//! reference's kernel/user_namespace.c.
//!
//! A map is a list of extents, `first lower_first count`: the `count` ids
//! from `first` in the namespace are the `count` ids from `lower_first`
//! in the parent namespace. A map is written once, through
//! /proc/<pid>/uid_map or /proc/<pid>/gid_map, under the reference's
//! rules of who may write what (map_write, new_idmap_permitted,
//! verify_root_map).
//!
//! Ids here are those of the initial namespace (the reference's kernel
//! ids). An extent's lower side is translated through the parent's map
//! when a map is installed, and shown through the reader's map when the
//! file is read.
//!
//! Until 2026-12-09 a user namespace had no maps and procfs had no files
//! for them. The service manager sets `PrivateUsers=yes` up through
//! these three files (it writes "deny" to setgroups, then the gid map
//! and the uid map of its child from the parent process), so every
//! service with the option failed to start with 217/USER.

#![forbid(unsafe_code)]
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::Ordering;

use super::ns::UserNamespace;
use super::task::Task;
use crate::sync::spinlock::Spinlock;

/// The reference's UID_GID_MAP_MAX_BASE_EXTENTS: up to this many extents
/// a map shows in the order they were written.
pub const MAX_BASE_EXTENTS: usize = 5;
/// The reference's UID_GID_MAP_MAX_EXTENTS: the most extents one write
/// may hold.
pub const MAX_EXTENTS: usize = 340;

/// overflowuid and overflowgid: the id a reader sees for one its own
/// namespace has no mapping for.
pub const OVERFLOW_ID: u32 = 65534;

const CAP_SETGID: u32 = crate::security::CAP_SETGID;
const CAP_SETUID: u32 = crate::security::CAP_SETUID;
const CAP_SETFCAP: u32 = crate::security::CAP_SETFCAP;
const CAP_SYS_ADMIN: u32 = crate::security::CAP_SYS_ADMIN;

const EPERM: i32 = -1;
const EINVAL: i32 = -22;

/// One line of a map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdExtent {
    /// The first id in the namespace.
    pub first: u32,
    /// The first id of the range, in the initial namespace's ids.
    pub lower_first: u32,
    pub count: u32,
}

/// A uid map or a gid map of one namespace (the reference's uid_gid_map).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct IdMap {
    /// In the order they were written.
    pub extents: Vec<IdExtent>,
}

impl IdMap {
    /// The initial namespace's map: every id is itself, up to the last
    /// valid one ((uid_t)-1 is no id).
    pub fn full() -> Self {
        Self {
            extents: alloc::vec![IdExtent {
                first: 0,
                lower_first: 0,
                count: u32::MAX,
            }],
        }
    }

    pub fn len(&self) -> usize {
        self.extents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.extents.is_empty()
    }

    /// map_id_down: an id of the namespace as an id of the initial
    /// namespace, or None when the namespace has no mapping for it.
    pub fn down(&self, id: u32) -> Option<u32> {
        self.extents
            .iter()
            .find(|e| id >= e.first && id - e.first < e.count)
            .map(|e| e.lower_first.wrapping_add(id - e.first))
    }

    /// map_id_range_down: where the range of `count` ids from `first`
    /// starts in the initial namespace. The whole range has to lie in one
    /// extent.
    pub fn down_range(&self, first: u32, count: u32) -> Option<u32> {
        self.extents
            .iter()
            .find(|e| {
                let last = e.first.wrapping_add(e.count).wrapping_sub(1);
                first >= e.first && first <= last && (count == 0 || last - first >= count - 1)
            })
            .map(|e| e.lower_first.wrapping_add(first - e.first))
    }

    /// map_id_up: an id of the initial namespace as an id of this
    /// namespace, or None when there is no mapping for it.
    pub fn up(&self, id: u32) -> Option<u32> {
        self.extents
            .iter()
            .find(|e| id >= e.lower_first && id - e.lower_first < e.count)
            .map(|e| e.first.wrapping_add(id - e.lower_first))
    }

    /// from_kuid_munged: `up`, with the overflow id for one without a
    /// mapping.
    pub fn up_munged(&self, id: u32) -> u32 {
        self.up(id).unwrap_or(OVERFLOW_ID)
    }
}

/// Which map of a namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdKind {
    Uid,
    Gid,
}

impl IdKind {
    fn capability(self) -> u32 {
        match self {
            IdKind::Uid => CAP_SETUID,
            IdKind::Gid => CAP_SETGID,
        }
    }

    fn map_of(self, ns: &UserNamespace) -> &Spinlock<IdMap> {
        match self {
            IdKind::Uid => &ns.uid_map,
            IdKind::Gid => &ns.gid_map,
        }
    }
}

/// What a task's credentials were when it opened a file (the reference's
/// file->f_cred), or are now (current_cred()).
#[derive(Clone)]
pub struct CredView {
    pub euid: u32,
    pub egid: u32,
    /// The task's user namespace.
    pub user_ns: Arc<UserNamespace>,
    /// The effective capability set.
    pub cap_effective: u64,
}

impl CredView {
    pub fn of(task: &Task) -> Self {
        let cred = task.cred();
        Self {
            euid: cred.euid,
            egid: cred.egid,
            user_ns: super::ns::task_user_ns(task),
            cap_effective: cred.cap_effective.bits(),
        }
    }
}

/// cap_capable: does the credential hold `cap` in the namespace? In its
/// own namespace it is the effective set; the owner of a child of its
/// namespace holds every capability there; a capability of an ancestor
/// namespace covers the descendants. Any other namespace is out of reach.
pub fn ns_capable(cred: &CredView, ns: &UserNamespace, cap: u32) -> bool {
    let own = cred.user_ns.as_ref();
    let mut cur = ns;
    loop {
        if ptr::eq(cur, own) {
            return cred.cap_effective & (1u64 << cap) != 0;
        }
        match &cur.parent {
            None => return false,
            Some(parent) => {
                if ptr::eq(parent.as_ref(), own) && cur.owner == cred.euid {
                    return true;
                }
                cur = parent;
            }
        }
    }
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// skip_spaces.
fn skip_spaces(text: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < text.len() && is_space(text[i]) {
        i += 1;
    }
    &text[i..]
}

/// simple_strtoul in base 10: leading spaces skipped, then digits; the
/// value is the digits' as u64 cut to 32 bits. None when there is no
/// digit, which leaves the position where it was.
fn strtoul(text: &[u8]) -> Option<(u32, &[u8])> {
    let digits = skip_spaces(text);
    let mut end = 0;
    let mut value: u64 = 0;
    while end < digits.len() && digits[end].is_ascii_digit() {
        value = value.wrapping_mul(10).wrapping_add((digits[end] - b'0') as u64);
        end += 1;
    }
    if end == 0 {
        return None;
    }
    Some((value as u32, &digits[end..]))
}

fn ends_with_space(text: &[u8]) -> bool {
    text.first().is_some_and(|b| is_space(*b))
}

/// mappings_overlap: does the extent share an id with one already in the
/// new map, on either side?
fn overlaps(extents: &[IdExtent], new: &IdExtent) -> bool {
    let last = |first: u32, count: u32| first.wrapping_add(count).wrapping_sub(1);
    let (upper_last, lower_last) = (last(new.first, new.count), last(new.lower_first, new.count));
    extents.iter().any(|e| {
        (e.first <= upper_last && last(e.first, e.count) >= new.first)
            || (e.lower_first <= lower_last && last(e.lower_first, e.count) >= new.lower_first)
    })
}

/// The parse half of map_write: one extent per line, `first lower_first
/// count`, each checked on its own and against the lines before it.
/// EINVAL for everything the reference rejects there.
pub fn parse_map(buf: &[u8]) -> Result<Vec<IdExtent>, i32> {
    // A newline ends a line; one that ends the write opens no new one.
    let text = buf.strip_suffix(b"\n").unwrap_or(buf);
    let lines: Vec<&[u8]> = text.split(|b| *b == b'\n').collect();
    let mut extents: Vec<IdExtent> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let (first, rest) = strtoul(line).ok_or(EINVAL)?;
        if !ends_with_space(rest) {
            return Err(EINVAL);
        }
        let (lower_first, rest) = strtoul(rest).ok_or(EINVAL)?;
        if !ends_with_space(rest) {
            return Err(EINVAL);
        }
        // After the count the line may end.
        let (count, rest) = match strtoul(rest) {
            Some((count, rest)) => (count, rest),
            None => (0, rest),
        };
        if !rest.is_empty() && !ends_with_space(rest) {
            return Err(EINVAL);
        }
        // No trailing junk on the line.
        if !skip_spaces(rest).is_empty() {
            return Err(EINVAL);
        }
        // Valid starting values, and a count that is not zero and does
        // not make the extent wrap.
        if first == u32::MAX || lower_first == u32::MAX {
            return Err(EINVAL);
        }
        if first.wrapping_add(count) <= first || lower_first.wrapping_add(count) <= lower_first {
            return Err(EINVAL);
        }
        let extent = IdExtent {
            first,
            lower_first,
            count,
        };
        if overlaps(&extents, &extent) {
            return Err(EINVAL);
        }
        if extents.len() + 1 == MAX_EXTENTS && i + 1 < lines.len() {
            return Err(EINVAL);
        }
        extents.push(extent);
    }
    Ok(extents)
}

/// verify_root_map: a map that gives the namespace the parent's uid 0
/// lets the processes in it write file capabilities that hold in the
/// parent's ancestors, so the writer has to hold CAP_SETFCAP there: the
/// parent had it when the namespace was made, for a task writing its own
/// map; the opener of the file holds it, for any other writer.
fn verify_root_map(ns: &UserNamespace, opener: &CredView, extents: &[IdExtent]) -> bool {
    if !extents.iter().any(|e| e.lower_first == 0) {
        return true;
    }
    if ptr::eq(opener.user_ns.as_ref(), ns) {
        ns.parent_could_setfcap
    } else {
        match &ns.parent {
            Some(parent) => ns_capable(opener, parent, CAP_SETFCAP),
            None => false,
        }
    }
}

/// new_idmap_permitted: may this map be written at all? A task may map
/// one id to itself (its effective uid; its effective gid once setgroups
/// is denied); anything else needs CAP_SETUID or CAP_SETGID over the
/// parent namespace, held by the writing task and by the opener of the
/// file.
pub fn new_idmap_permitted(
    ns: &UserNamespace,
    kind: IdKind,
    opener: &CredView,
    writer: &CredView,
    extents: &[IdExtent],
) -> bool {
    if kind == IdKind::Uid && !verify_root_map(ns, opener, extents) {
        return false;
    }
    let cap = kind.capability();
    let parent = match &ns.parent {
        Some(p) => p,
        None => return false,
    };
    if extents.len() == 1 && extents[0].count == 1 && ns.owner == opener.euid {
        let id = extents[0].lower_first;
        let maps_to_self = match kind {
            IdKind::Uid => kind.map_of(parent).lock().down(id) == Some(opener.euid),
            IdKind::Gid => {
                !ns.setgroups_allowed.load(Ordering::Acquire)
                    && kind.map_of(parent).lock().down(id) == Some(opener.egid)
            }
        };
        if maps_to_self {
            return true;
        }
    }
    ns_capable(writer, parent, cap) && ns_capable(opener, parent, cap)
}

/// The reference's map_write for one map of `ns`. `opener` is the
/// credential that opened the file, `writer` the writing task's, `buf`
/// the whole write at `offset`. Returns the number of bytes taken.
pub fn write_map(
    ns: &Arc<UserNamespace>,
    kind: IdKind,
    opener: &CredView,
    writer: &CredView,
    buf: &[u8],
    offset: usize,
) -> Result<usize, i32> {
    // proc_uid_map_write, proc_gid_map_write: the initial namespace's
    // maps are fixed, and the file is written from the namespace itself
    // or from its parent.
    let parent = match ns.parent.as_ref() {
        Some(p) => p,
        None => return Err(EPERM),
    };
    let opener_ns = opener.user_ns.as_ref();
    if !(ptr::eq(opener_ns, ns.as_ref()) || ptr::eq(opener_ns, parent.as_ref())) {
        return Err(EPERM);
    }

    // Only writes smaller than a page, at the beginning of the file.
    if offset != 0 || buf.len() >= 4096 {
        return Err(EINVAL);
    }

    // The order of the refusals is the reference's.
    let map = kind.map_of(ns);
    // Only one successful write.
    if !map.lock().is_empty() {
        return Err(EPERM);
    }
    // Adjusting the namespace needs capabilities on it.
    if !ns_capable(opener, ns, CAP_SYS_ADMIN) {
        return Err(EPERM);
    }

    let mut extents = parse_map(buf)?;
    // The write has to hold at least one extent.
    if extents.is_empty() {
        return Err(EINVAL);
    }
    if !new_idmap_permitted(ns, kind, opener, writer, &extents) {
        return Err(EPERM);
    }
    // Map the lower ids from the parent namespace to the initial one's.
    {
        let parent_map = kind.map_of(parent).lock();
        for e in extents.iter_mut() {
            match parent_map.down_range(e.lower_first, e.count) {
                Some(lower) => e.lower_first = lower,
                None => return Err(EPERM),
            }
        }
    }
    // Install. A writer that lost a race to another is refused here,
    // where the reference refuses it at the first check under its mutex.
    let mut map = map.lock();
    if !map.is_empty() {
        return Err(EPERM);
    }
    map.extents = extents;
    Ok(buf.len())
}

/// The content of /proc/<pid>/uid_map (gid_map) for a reader in
/// `viewer`: one line per extent — `first`, the lower id as the reader
/// sees it, and `count`, ten columns each. Up to five extents come in
/// the order they were written; more come sorted by their lower id.
pub fn show_map(ns: &Arc<UserNamespace>, kind: IdKind, viewer: &Arc<UserNamespace>) -> String {
    // The lower ids are shown in the reader's namespace; a reader in the
    // namespace itself sees them in the parent's (uid_m_show).
    let lower: &UserNamespace = if ptr::eq(viewer.as_ref(), ns.as_ref()) {
        ns.parent.as_deref().unwrap_or(viewer.as_ref())
    } else {
        viewer.as_ref()
    };
    let lower_extents = kind.map_of(lower).lock().extents.clone();
    let lower_map = IdMap {
        extents: lower_extents,
    };
    let mut extents = kind.map_of(ns).lock().extents.clone();
    if extents.len() > MAX_BASE_EXTENTS {
        extents.sort_by_key(|e| e.lower_first);
    }
    let mut out = String::new();
    for e in &extents {
        out.push_str(&alloc::format!(
            "{:>10} {:>10} {:>10}\n",
            e.first,
            lower_map.up_munged(e.lower_first),
            e.count
        ));
    }
    out
}

/// proc_setgroups_show: "allow" or "deny".
pub fn show_setgroups(ns: &UserNamespace) -> &'static str {
    if ns.setgroups_allowed.load(Ordering::Acquire) {
        "allow\n"
    } else {
        "deny\n"
    }
}

/// proc_setgroups_write: "deny" cannot be undone, and cannot come after
/// the gid map.
pub fn write_setgroups(ns: &UserNamespace, buf: &[u8], offset: usize) -> Result<usize, i32> {
    // Only a very narrow range of strings, at the beginning of the file.
    if offset != 0 || buf.len() >= 8 {
        return Err(EINVAL);
    }
    let (allow, rest) = if let Some(rest) = buf.strip_prefix(b"allow") {
        (true, rest)
    } else if let Some(rest) = buf.strip_prefix(b"deny") {
        (false, rest)
    } else {
        return Err(EINVAL);
    };
    // No trailing junk on the line.
    if !skip_spaces(rest).is_empty() {
        return Err(EINVAL);
    }

    if allow {
        // Enabling setgroups after it was disabled is not allowed.
        if !ns.setgroups_allowed.load(Ordering::Acquire) {
            return Err(EPERM);
        }
    } else {
        // Disabling setgroups after the gid map was written is not
        // allowed.
        if !ns.gid_map.lock().is_empty() {
            return Err(EPERM);
        }
        ns.setgroups_allowed.store(false, Ordering::Release);
    }
    Ok(buf.len())
}

/// userns_may_setgroups: setgroups(2) needs a gid map, and has not been
/// denied in the namespace.
pub fn may_setgroups(ns: &UserNamespace) -> bool {
    !ns.gid_map.lock().is_empty() && ns.setgroups_allowed.load(Ordering::Acquire)
}
