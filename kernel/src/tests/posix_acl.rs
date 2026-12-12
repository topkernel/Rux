//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The access control lists of POSIX on their own (tests/posix_acl.rs):
//! the form of the attribute, the form ext4 keeps on the disk, what a
//! task may set, the bits of the mode a list stands for, what it says to
//! a task, and how a new inode and a new mode change it. The lists with
//! the VFS on top are in tests/posix_acl_vfs.rs.
//!
//! The lists are those an OH service writes for its database directory
//! (`SqliteUtils::SetDbDirGid` of the image): the owner, the group of
//! the directory and another group have every right, the rest has none,
//! and the mask is the union of them.

use alloc::vec;
use alloc::vec::Vec;

use super::{test_fail, test_group_start, test_pass};
use crate::errno::Errno;
use crate::fs::posix_acl::{self, Entry, Verdict};
use crate::process::task::Cred;

const NAME: &str = "fs: the access control lists of POSIX";

const RWX: u16 = posix_acl::ACL_READ | posix_acl::ACL_WRITE | posix_acl::ACL_EXECUTE;
const RX: u16 = posix_acl::ACL_READ | posix_acl::ACL_EXECUTE;
const RW: u16 = posix_acl::ACL_READ | posix_acl::ACL_WRITE;
const R: u16 = posix_acl::ACL_READ;
const NONE: u16 = 0;
const OWNER: u32 = 3057;
const DB_GROUP: u32 = 3012;

fn entry(tag: u16, perm: u16, id: u32) -> Entry {
    Entry { tag, perm, id }
}

fn owner(perm: u16) -> Entry {
    entry(posix_acl::ACL_USER_OBJ, perm, posix_acl::UNDEFINED_ID)
}

fn group(perm: u16) -> Entry {
    entry(posix_acl::ACL_GROUP_OBJ, perm, posix_acl::UNDEFINED_ID)
}

fn named_group(perm: u16, id: u32) -> Entry {
    entry(posix_acl::ACL_GROUP, perm, id)
}

fn mask(perm: u16) -> Entry {
    entry(posix_acl::ACL_MASK, perm, posix_acl::UNDEFINED_ID)
}

fn rest(perm: u16) -> Entry {
    entry(posix_acl::ACL_OTHER, perm, posix_acl::UNDEFINED_ID)
}

/// The list of a database directory of the image, in the order its
/// writer sorts the entries (the tag first, then the id).
fn image_list() -> Vec<Entry> {
    vec![owner(RWX), group(RWX), named_group(RWX, DB_GROUP), mask(RWX), rest(NONE)]
}

/// The credentials of a task without a capability.
fn task(fsuid: u32, fsgid: u32, groups: &[u32]) -> Cred {
    let mut cred = Cred::new_init();
    cred.uid = fsuid;
    cred.euid = fsuid;
    cred.fsuid = fsuid;
    cred.gid = fsgid;
    cred.egid = fsgid;
    cred.fsgid = fsgid;
    cred.groups = groups.to_vec();
    cred.cap_effective = crate::security::capability::Cap::EMPTY;
    cred.cap_permitted = crate::security::capability::Cap::EMPTY;
    cred
}

/// What the list says to a task that is not the owner.
fn says(list: &[Entry], fsuid: u32, fsgid: u32, want: u32) -> Result<Verdict, Errno> {
    posix_acl::permission(list, OWNER, OWNER, fsuid, fsgid, &[], want)
}

pub fn test_posix_acl() {
    test_group_start(NAME);

    macro_rules! check {
        ($name:expr, $cond:expr, $($arg:tt)*) => {
            if $cond {
                test_pass($name);
            } else {
                test_fail($name, &format!($($arg)*));
            }
        };
    }
    let READ = crate::fs::permission::MAY_READ;
    let WRITE = crate::fs::permission::MAY_WRITE;
    let EXEC = crate::fs::permission::MAY_EXEC;
    use alloc::format;

    // ---- the form of the attribute -----------------------------------------
    let image = posix_acl::to_xattr(&image_list());
    check!("posix acl: the form of the attribute has eight bytes per entry",
        image.len() == 4 + 8 * 5 && image[..4] == [2, 0, 0, 0],
        "the form is {} bytes", image.len());
    check!("posix acl: the list of the image reads",
        posix_acl::from_xattr(&image) == Ok(image_list()),
        "the list is {:?}", posix_acl::from_xattr(&image));
    let mut other_ids = image_list();
    other_ids[0].id = 7;
    check!("posix acl: an entry that names nobody is written with the id -1",
        posix_acl::to_xattr(&other_ids) == image,
        "the form is {:?}", posix_acl::to_xattr(&other_ids));
    check!("posix acl: a value without an entry is the empty list",
        posix_acl::from_xattr(&[2, 0, 0, 0]) == Ok(vec![]),
        "the list is {:?}", posix_acl::from_xattr(&[2, 0, 0, 0]));
    check!("posix acl: a size that is not whole entries does not read",
        posix_acl::from_xattr(&image[..5]) == Err(Errno::InvalidArgument)
            && posix_acl::from_xattr(&image[..11]) == Err(Errno::InvalidArgument)
            && posix_acl::from_xattr(&image[..3]) == Err(Errno::InvalidArgument),
        "a size was taken");
    check!("posix acl: another version is not supported",
        posix_acl::from_xattr(&[1, 0, 0, 0]) == Err(Errno::OperationNotSupported),
        "the list is {:?}", posix_acl::from_xattr(&[1, 0, 0, 0]));
    check!("posix acl: a tag that does not exist does not read",
        posix_acl::from_xattr(&[2, 0, 0, 0, 0x40, 0, 7, 0, 0, 0, 0, 0]) == Err(Errno::InvalidArgument),
        "the list is {:?}", posix_acl::from_xattr(&[2, 0, 0, 0, 0x40, 0, 7, 0, 0, 0, 0, 0]));

    // ---- the form on the disk -----------------------------------------------
    let disk = posix_acl::to_disk(&image_list());
    check!("posix acl: the form on the disk is the shorter one",
        disk.len() == 4 + 4 + 4 + 8 + 4 + 4 && disk[..4] == [2, 0, 0, 0],
        "the form is {} bytes", disk.len());
    check!("posix acl: the list reads back from the form on the disk",
        posix_acl::from_disk(&disk) == Ok(image_list()),
        "the list is {:?}", posix_acl::from_disk(&disk));
    check!("posix acl: a list cut short on the disk does not read",
        posix_acl::from_disk(&disk[..disk.len() - 1]) == Err(Errno::InvalidArgument),
        "the list is {:?}", posix_acl::from_disk(&disk[..disk.len() - 1]));
    check!("posix acl: no bytes on the disk is no list",
        posix_acl::from_disk(&[]) == Err(Errno::InvalidArgument)
            && posix_acl::from_disk(&[2, 0, 0, 0, 2, 0]) == Err(Errno::InvalidArgument),
        "a list was read");
    let with_user =
        vec![owner(RWX), entry(posix_acl::ACL_USER, RW, 3058), group(RX), mask(RWX), rest(NONE)];
    check!("posix acl: the form on the disk makes the round trip with a named user",
        posix_acl::from_disk(&posix_acl::to_disk(&with_user)) == Ok(with_user.clone()),
        "the list is {:?}", posix_acl::from_disk(&posix_acl::to_disk(&with_user)));

    // ---- what a task may set ------------------------------------------------
    check!("posix acl: the owner, the group and the rest are a list",
        posix_acl::valid(&[owner(RWX), group(RX), rest(R)])
            == Ok(()),
        "the list was refused");
    check!("posix acl: a mask alone is a list",
        posix_acl::valid(&[owner(RWX), group(RWX), mask(RX), rest(NONE)]) == Ok(()),
        "the list was refused");
    check!("posix acl: a list that names another group needs a mask",
        posix_acl::valid(&[owner(RWX), group(RWX), named_group(RWX, DB_GROUP), rest(NONE)])
            == Err(Errno::InvalidArgument),
        "the list was taken");
    check!("posix acl: the entries have an order",
        posix_acl::valid(&[owner(RWX), group(RWX), mask(RWX), named_group(RWX, DB_GROUP), rest(NONE)])
            == Err(Errno::InvalidArgument)
            && posix_acl::valid(&[owner(RWX), owner(RWX), group(RWX), rest(NONE)])
                == Err(Errno::InvalidArgument)
            && posix_acl::valid(&[group(RWX), owner(RWX), rest(NONE)]) == Err(Errno::InvalidArgument),
        "a list out of order was taken");
    check!("posix acl: the permission bits are read, write and execute",
        posix_acl::valid(&[owner(0o10), group(RX), rest(R)]) == Err(Errno::InvalidArgument),
        "the list was taken");
    check!("posix acl: a list has to end with the rest",
        posix_acl::valid(&[]) == Err(Errno::InvalidArgument)
            && posix_acl::valid(&[owner(RWX), rest(R)]) == Err(Errno::InvalidArgument)
            && posix_acl::valid(&[owner(RWX), group(RX)]) == Err(Errno::InvalidArgument),
        "a list without the rest was taken");

    // ---- the bits of the mode -----------------------------------------------
    let mut mode = 0o100_644;
    check!("posix acl: the owner, the group and the rest are the bits of the mode",
        posix_acl::equiv_mode(&[owner(RW), group(R), rest(R)], &mut mode) == Ok(false)
            && mode == 0o100_644,
        "the mode is {:#o}", mode);
    let mut mode = 0o100_600;
    check!("posix acl: the bits of the group of the mode are those of the mask",
        posix_acl::equiv_mode(&[owner(RWX), group(RWX), mask(RX), rest(R)], &mut mode)
            == Ok(true)
            && mode == 0o100_754,
        "the mode is {:#o}", mode);
    let mut mode = 0o100_600;
    check!("posix acl: a named user keeps the list",
        posix_acl::equiv_mode(&[owner(RWX), entry(posix_acl::ACL_USER, RW, 3058), group(RX), rest(R)], &mut mode)
            == Ok(true)
            && mode == 0o100_754,
        "the mode is {:#o}", mode);

    // ---- what the list says -------------------------------------------------
    let list = vec![owner(RWX), group(RWX), named_group(RX, DB_GROUP), mask(RWX), rest(R)];
    check!("posix acl: the owner is judged by its entry alone",
        says(&list, OWNER, OWNER, READ | WRITE | EXEC) == Ok(Verdict::Granted),
        "the list says {:?}", says(&list, OWNER, OWNER, READ | WRITE | EXEC));
    let strict = vec![owner(R), group(RWX), rest(RWX)];
    check!("posix acl: the owner gets nothing from the group and the rest",
        says(&strict, OWNER, OWNER, WRITE) == Ok(Verdict::Denied),
        "the list says {:?}", says(&strict, OWNER, OWNER, WRITE));
    check!("posix acl: a group the list names gets what its entry and the mask both grant",
        says(&list, 9999, DB_GROUP, READ) == Ok(Verdict::Granted)
            && says(&list, 9999, DB_GROUP, EXEC) == Ok(Verdict::Granted)
            && says(&list, 9999, DB_GROUP, WRITE) == Ok(Verdict::Denied),
        "the list says {:?} for a write",
        says(&list, 9999, DB_GROUP, WRITE));
    check!("posix acl: the bits the mask leaves out are out",
        says(&[owner(RWX), group(RWX), named_group(RX, DB_GROUP), mask(R), rest(NONE)], 9999, DB_GROUP, READ)
            == Ok(Verdict::Granted)
            && says(&[owner(RWX), group(RWX), named_group(RX, DB_GROUP), mask(R), rest(NONE)], 9999, DB_GROUP, EXEC)
                == Ok(Verdict::Denied),
        "the list gave the execute bit");
    check!("posix acl: a group of the inode is named by the entry of the group",
        says(&list, 9999, OWNER, WRITE) == Ok(Verdict::Granted),
        "the list says {:?}", says(&list, 9999, OWNER, WRITE));
    check!("posix acl: a task that no entry names gets what the rest gets",
        says(&list, 9999, 9999, READ) == Ok(Verdict::Granted)
            && says(&list, 9999, 9999, WRITE) == Ok(Verdict::Denied),
        "the list says {:?} for a read", says(&list, 9999, 9999, READ));
    let shut = vec![owner(RWX), group(NONE), rest(RWX)];
    check!("posix acl: a group whose entry grants nothing is refused the entry of the rest",
        says(&shut, 9999, OWNER, READ) == Ok(Verdict::Denied)
            && says(&shut, 9999, 9999, READ) == Ok(Verdict::Granted),
        "the list says {:?} to the group", says(&shut, 9999, OWNER, READ));
    let user = vec![owner(RWX), entry(posix_acl::ACL_USER, RX, 3058), group(NONE), mask(RWX), rest(NONE)];
    check!("posix acl: a user the list names gets its entry and the mask",
        says(&user, 3058, 9999, READ | EXEC) == Ok(Verdict::Granted)
            && says(&user, 3058, 9999, WRITE) == Ok(Verdict::Denied),
        "the list says {:?} for a write", says(&user, 3058, 9999, WRITE));
    check!("posix acl: the supplementary groups of a task are looked at",
        posix_acl::permission(&list, OWNER, OWNER, 9999, 9999, &[DB_GROUP], READ)
            == Ok(Verdict::Granted),
        "the list says {:?}",
        posix_acl::permission(&list, OWNER, OWNER, 9999, 9999, &[DB_GROUP], READ));
    check!("posix acl: a list without an entry for the rest is an error",
        says(&[owner(RWX), group(RWX), rest(NONE)][..2], 9999, 9999, READ) == Err(Errno::IOError),
        "the list says {:?}",
        says(&[owner(RWX), group(RWX), rest(NONE)][..2], 9999, 9999, READ));

    // ---- a new inode --------------------------------------------------------
    let mut made = image_list();
    let mut mode = 0o100_664;
    check!("posix acl: a file made in the directory keeps what the list and the mode both grant",
        posix_acl::create_masq(&mut made, &mut mode) == Ok(true)
            && made == vec![owner(RW), group(RWX), named_group(RWX, DB_GROUP), mask(RW), rest(NONE)]
            && mode == 0o100_660,
        "the list is {:?} and the mode is {:#o}", made, mode);
    let mut made = image_list();
    let mut mode = 0o100_666;
    check!("posix acl: the rest of the list narrows the mode asked for",
        posix_acl::create_masq(&mut made, &mut mode) == Ok(true) && mode == 0o100_660,
        "the mode is {:#o}", mode);
    let mut made = image_list();
    let mut mode = 0o40_700;
    check!("posix acl: a directory made with the owner alone keeps the named group",
        // The entry of the group of the inode stays; the mask is what narrows.
        posix_acl::create_masq(&mut made, &mut mode) == Ok(true)
            && made == vec![owner(RWX), group(RWX), named_group(RWX, DB_GROUP), mask(NONE), rest(NONE)]
            && mode == 0o40_700,
        "the list is {:?} and the mode is {:#o}", made, mode);
    let mut plain = vec![owner(RWX), group(RX), rest(RX)];
    let mut mode = 0o40_775;
    check!("posix acl: a list that says no more than the mode is not kept",
        posix_acl::create_masq(&mut plain, &mut mode) == Ok(false)
            && plain == vec![owner(RWX), group(RX), rest(RX)]
            && mode == 0o40_755,
        "the list is {:?} and the mode is {:#o}", plain, mode);

    // ---- a new mode ---------------------------------------------------------
    let mut changed = list.clone();
    check!("posix acl: the owner, the rest and the mask take the bits of a new mode",
        posix_acl::chmod_masq(&mut changed, 0o700) == Ok(())
            && changed == vec![owner(RWX), group(RWX), named_group(RX, DB_GROUP), mask(NONE), rest(NONE)],
        "the list is {:?}", changed);
    let mut changed = vec![owner(RWX), group(RWX), entry(posix_acl::ACL_USER, RWX, 3058), rest(R)];
    check!("posix acl: the group of the inode takes the group bits when the list has no mask",
        posix_acl::chmod_masq(&mut changed, 0o754) == Ok(())
            && changed == vec![owner(RWX), group(RX), entry(posix_acl::ACL_USER, RWX, 3058), rest(R)],
        "the list is {:?}", changed);

    // ---- the bits of the access asked for ----------------------------------
    check!("posix acl: the bits outside read, write and execute play no part",
        says(&list, 9999, DB_GROUP, READ | EXEC | 0o100) == Ok(Verdict::Granted),
        "the list says {:?}",
        says(&list, 9999, DB_GROUP, READ | EXEC | 0o100));
}
