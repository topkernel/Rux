//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Access control lists of POSIX (fs/posix_acl.c and acl_permission_check
//! in fs/namei.c of the reference).
//!
//! An inode keeps two lists in its extended attributes.
//! `system.posix_acl_access` says who may use the inode, in the place of
//! the group and the other bits of its mode; `system.posix_acl_default`
//! is what a directory hands to the files created in it. A list is made
//! of entries in a fixed order: one for the owner, any number for other
//! users, one for the group of the inode, any number for other groups,
//! one mask, and one for the rest.
//!
//! A task that is not the owner gets what the first entry that names it
//! and grants the access says, and the mask on top of it when the entry
//! names another user or another group. When an entry names the task
//! and does not grant the access, the task gets nothing, even when the
//! entry for the rest would grant it. A task that no entry names gets
//! what the entry for the rest grants. The owner is judged by the bits
//! of the owner alone.
//!
//! The form in the attribute is the version, then eight bytes per entry:
//! the tag, the permission bits, and the user or the group of the entry
//! (posix_acl_xattr.h of the reference). The form ext4 keeps on the disk
//! is shorter: four bytes for an entry that names nobody.
#![forbid(unsafe_code)]

use alloc::vec::Vec;

use crate::errno::Errno;

pub const ACL_USER_OBJ: u16 = 0x01;
pub const ACL_USER: u16 = 0x02;
pub const ACL_GROUP_OBJ: u16 = 0x04;
pub const ACL_GROUP: u16 = 0x08;
pub const ACL_MASK: u16 = 0x10;
pub const ACL_OTHER: u16 = 0x20;

pub const ACL_EXECUTE: u16 = 0o1;
pub const ACL_WRITE: u16 = 0o2;
pub const ACL_READ: u16 = 0o4;

/// ACL_UNDEFINED_ID: the user or the group of an entry that names none.
pub const UNDEFINED_ID: u32 = u32::MAX;
/// POSIX_ACL_XATTR_VERSION
const XATTR_VERSION: u32 = 0x0002;

pub const XATTR_ACCESS: &[u8] = b"system.posix_acl_access";
pub const XATTR_DEFAULT: &[u8] = b"system.posix_acl_default";

const HEADER_SIZE: usize = 4;
const ENTRY_SIZE: usize = 8;

/// One entry of a list (`struct posix_acl_entry`): the tag, the
/// permission bits, and for another user or another group its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub tag: u16,
    pub perm: u16,
    pub id: u32,
}

fn u16_at(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

/// The list in the form of the attribute (`posix_acl_from_xattr`). A
/// size that is not the header and whole entries, or a tag that does
/// not exist, is EINVAL; another version is EOPNOTSUPP. A value without
/// an entry is the empty list, which removes the list.
pub fn from_xattr(value: &[u8]) -> Result<Vec<Entry>, Errno> {
    if value.len() < HEADER_SIZE || (value.len() - HEADER_SIZE) % ENTRY_SIZE != 0 {
        return Err(Errno::InvalidArgument);
    }
    if u32_at(value, 0) != XATTR_VERSION {
        return Err(Errno::OperationNotSupported);
    }
    let mut list = Vec::with_capacity((value.len() - HEADER_SIZE) / ENTRY_SIZE);
    for raw in value[HEADER_SIZE..].chunks_exact(ENTRY_SIZE) {
        let tag = u16_at(raw, 0);
        match tag {
            ACL_USER_OBJ | ACL_USER | ACL_GROUP_OBJ | ACL_GROUP | ACL_MASK | ACL_OTHER => {}
            _ => return Err(Errno::InvalidArgument),
        }
        list.push(Entry {
            tag,
            perm: u16_at(raw, 2),
            id: u32_at(raw, 4),
        });
    }
    Ok(list)
}

/// The form of the attribute of a list (`posix_acl_to_xattr`).
pub fn to_xattr(list: &[Entry]) -> Vec<u8> {
    let mut value = Vec::with_capacity(HEADER_SIZE + ENTRY_SIZE * list.len());
    value.extend_from_slice(&XATTR_VERSION.to_le_bytes());
    for entry in list {
        value.extend_from_slice(&entry.tag.to_le_bytes());
        value.extend_from_slice(&entry.perm.to_le_bytes());
        let id = if entry.tag == ACL_USER || entry.tag == ACL_GROUP {
            entry.id
        } else {
            UNDEFINED_ID
        };
        value.extend_from_slice(&id.to_le_bytes());
    }
    value
}

/// The list in the form ext4 keeps on the disk (`ext4_acl_from_disk` in
/// fs/ext4/acl.c of the reference): the version, then four bytes for
/// the owner, the group of the inode, the mask and the rest, and eight
/// for another user or another group. The value has to end with its
/// last entry.
pub fn from_disk(value: &[u8]) -> Result<Vec<Entry>, Errno> {
    let bad = Err(Errno::InvalidArgument);
    if value.len() < HEADER_SIZE || u32_at(value, 0) != XATTR_VERSION {
        return bad;
    }
    let mut list = Vec::new();
    let mut at = HEADER_SIZE;
    while at < value.len() {
        if at + 4 > value.len() {
            return bad;
        }
        let tag = u16_at(value, at);
        let perm = u16_at(value, at + 2);
        match tag {
            ACL_USER_OBJ | ACL_GROUP_OBJ | ACL_MASK | ACL_OTHER => {
                list.push(Entry { tag, perm, id: UNDEFINED_ID });
                at += 4;
            }
            ACL_USER | ACL_GROUP => {
                if at + ENTRY_SIZE > value.len() {
                    return bad;
                }
                list.push(Entry { tag, perm, id: u32_at(value, at + 4) });
                at += ENTRY_SIZE;
            }
            _ => return bad,
        }
    }
    Ok(list)
}

/// The form ext4 keeps a list in on the disk (`ext4_acl_to_disk`).
pub fn to_disk(list: &[Entry]) -> Vec<u8> {
    let mut value = Vec::with_capacity(HEADER_SIZE + 8 * list.len());
    value.extend_from_slice(&XATTR_VERSION.to_le_bytes());
    for entry in list {
        value.extend_from_slice(&entry.tag.to_le_bytes());
        value.extend_from_slice(&entry.perm.to_le_bytes());
        if entry.tag == ACL_USER || entry.tag == ACL_GROUP {
            value.extend_from_slice(&entry.id.to_le_bytes());
        }
    }
    value
}

/// Whether a list is one a task may set (`posix_acl_valid`): no
/// permission bit but read, write and execute, and the entries in their
/// order: the owner, other users, the group of the inode, other groups,
/// the mask, the rest. The mask is there when another user or another
/// group is.
pub fn valid(list: &[Entry]) -> Result<(), Errno> {
    // The places an entry may take, in the order of the list.
    const OWNER: u16 = 0;
    const USERS: u16 = 1;
    const GROUPS: u16 = 2;
    const AFTER_MASK: u16 = 3;
    const CLOSED: u16 = 4;
    let bad = Err(Errno::InvalidArgument);

    let mut place = OWNER;
    let mut needs_mask = false;
    for entry in list {
        if entry.perm & !(ACL_READ | ACL_WRITE | ACL_EXECUTE) != 0 {
            return bad;
        }
        let kept = match entry.tag {
            ACL_USER_OBJ if place == OWNER => USERS,
            ACL_USER if place == USERS => {
                needs_mask = true;
                USERS
            }
            ACL_GROUP_OBJ if place == USERS => GROUPS,
            ACL_GROUP if place == GROUPS => {
                needs_mask = true;
                GROUPS
            }
            ACL_MASK if place == GROUPS => AFTER_MASK,
            ACL_OTHER if place == AFTER_MASK || (place == GROUPS && !needs_mask) => CLOSED,
            _ => return bad,
        };
        place = kept;
    }
    if place == CLOSED {
        Ok(())
    } else {
        bad
    }
}

/// Whether a list says more than the bits of a mode
/// (`posix_acl_equiv_mode`): false when it names no other user and no
/// other group and has no mask. The nine bits of `mode` become those of
/// the list in both cases.
pub fn equiv_mode(list: &[Entry], mode: &mut u32) -> Result<bool, Errno> {
    let mut bits = 0u32;
    let mut more = false;
    for entry in list {
        let perm = (entry.perm & 0o7) as u32;
        match entry.tag {
            ACL_USER_OBJ => bits |= perm << 6,
            ACL_GROUP_OBJ => bits |= perm << 3,
            ACL_OTHER => bits |= perm,
            ACL_MASK => {
                bits = (bits & !0o070) | (perm << 3);
                more = true;
            }
            ACL_USER | ACL_GROUP => more = true,
            _ => return Err(Errno::InvalidArgument),
        }
    }
    *mode = (*mode & !0o777) | bits;
    Ok(more)
}

/// What a list says to a task that is not the owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Granted,
    Denied,
}

fn in_group(fsgid: u32, groups: &[u32], gid: u32) -> bool {
    fsgid == gid || groups.contains(&gid)
}

/// What the access list of an inode says to a task that is not its
/// owner (`posix_acl_permission`): the list, the owner and the group of
/// the inode, the ids of the task, and the access it wants (MAY_READ,
/// MAY_WRITE, MAY_EXEC). A list without an entry for the rest is EIO.
pub fn permission(
    list: &[Entry],
    owner: u32,
    group: u32,
    fsuid: u32,
    fsgid: u32,
    groups: &[u32],
    want: u32,
) -> Result<Verdict, Errno> {
    let want = want
        & (crate::fs::permission::MAY_READ | crate::fs::permission::MAY_WRITE | crate::fs::permission::MAY_EXEC);
    // An entry that names a group of the task without granting the access.
    let mut refused = false;
    for (at, entry) in list.iter().enumerate() {
        match entry.tag {
            ACL_USER_OBJ if owner == fsuid => return Ok(judged(entry.perm, want)),
            ACL_USER if entry.id == fsuid => return Ok(masked(list, at, entry.perm, want)),
            ACL_GROUP_OBJ if in_group(fsgid, groups, group) => {
                if granted(entry.perm, want) {
                    return Ok(masked(list, at, entry.perm, want));
                }
                refused = true;
            }
            ACL_GROUP if in_group(fsgid, groups, entry.id) => {
                if granted(entry.perm, want) {
                    return Ok(masked(list, at, entry.perm, want));
                }
                refused = true;
            }
            ACL_OTHER => {
                return Ok(if refused {
                    Verdict::Denied
                } else {
                    judged(entry.perm, want)
                })
            }
            _ => {}
        }
    }
    Err(Errno::IOError)
}

fn granted(perm: u16, want: u32) -> bool {
    perm as u32 & want == want
}

fn judged(perm: u16, want: u32) -> Verdict {
    if granted(perm, want) {
        Verdict::Granted
    } else {
        Verdict::Denied
    }
}

/// The access through an entry that names the task: the mask of the
/// list on top of it when the list has one.
fn masked(list: &[Entry], at: usize, perm: u16, want: u32) -> Verdict {
    for later in &list[at + 1..] {
        if later.tag == ACL_MASK {
            return judged(perm & later.perm, want);
        }
    }
    judged(perm, want)
}

/// The list a new inode takes from the default list of its directory,
/// with the mode asked for (`posix_acl_create_masq`): the two are
/// narrowed to each other, the owner, the group and the rest each in
/// its entry, and `mode` becomes what is left. Returns whether the list
/// still says more than the bits of the mode.
pub fn create_masq(list: &mut [Entry], mode: &mut u32) -> Result<bool, Errno> {
    let mut left = *mode & 0o777;
    let mut more = false;
    let mut group_at = None;
    let mut mask_at = None;
    for (at, entry) in list.iter_mut().enumerate() {
        match entry.tag {
            ACL_USER_OBJ => {
                entry.perm &= ((left >> 6) as u16) & 0o7;
                left &= ((entry.perm as u32) << 6) | !0o700;
            }
            ACL_USER | ACL_GROUP => more = true,
            ACL_GROUP_OBJ => group_at = Some(at),
            ACL_MASK => {
                mask_at = Some(at);
                more = true;
            }
            ACL_OTHER => {
                entry.perm &= (left as u16) & 0o7;
                left &= (entry.perm as u32) | !0o7;
            }
            _ => return Err(Errno::IOError),
        }
    }
    // The mask, or the group of the inode when the list has no mask,
    // takes what is left of the group bits.
    let shared_at = mask_at.or(group_at).ok_or(Errno::IOError)?;
    let shared = &mut list[shared_at];
    shared.perm &= ((left >> 3) as u16) & 0o7;
    left &= ((shared.perm as u32) << 3) | !0o070;
    *mode = (*mode & !0o777) | left;
    Ok(more)
}

/// The entries of the list after a change of the mode
/// (`__posix_acl_chmod_masq`): the owner, the rest and the mask (or the
/// group of the inode when the list has no mask) take the bits of the
/// new mode; the other users and the other groups keep theirs.
pub fn chmod_masq(list: &mut [Entry], mode: u32) -> Result<(), Errno> {
    let mut group_at = None;
    let mut mask_at = None;
    for (at, entry) in list.iter_mut().enumerate() {
        match entry.tag {
            ACL_USER_OBJ => entry.perm = ((mode & 0o700) >> 6) as u16,
            ACL_USER | ACL_GROUP => {}
            ACL_GROUP_OBJ => group_at = Some(at),
            ACL_MASK => mask_at = Some(at),
            ACL_OTHER => entry.perm = (mode & 0o7) as u16,
            _ => return Err(Errno::IOError),
        }
    }
    let shared_at = mask_at.or(group_at).ok_or(Errno::IOError)?;
    list[shared_at].perm = ((mode & 0o070) >> 3) as u16;
    Ok(())
}
