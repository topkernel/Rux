//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The access control lists of POSIX in the VFS (tests/posix_acl_vfs.rs):
//! what the four calls of the extended attributes do with the two lists,
//! how a task is judged by one, what chmod does to it, and what an
//! inode made in a directory with a default list takes from it. The
//! lists run on a tmpfs mounted for the test: the code under test is
//! the one every filesystem shares. The lists on their own are in
//! tests/posix_acl.rs.
//!
//! The runner is the root task, so it may set every list. That a task
//! which is not the owner of the inode and holds no CAP_FOWNER is
//! refused (EPERM) is left to the probe in the guest.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use super::{test_fail, test_group_start, test_pass};
use crate::errno::Errno;
use crate::fs::inode::{Inode, InodeMode};
use crate::fs::permission::{generic_permission, MAY_EXEC, MAY_READ, MAY_WRITE};
use crate::fs::posix_acl::{self, Entry};
use crate::fs::xattr;
use crate::process::task::Cred;

const NAME: &str = "fs: the access control lists of POSIX in the VFS";
const MP: &str = "/tmp/acltest";

const RWX: u16 = 7;
const RX: u16 = 5;
const RW: u16 = 6;
const R: u16 = 4;
const NONE: u16 = 0;
const DB_GROUP: u32 = 3012;
const OTHER_TASK: u32 = 9999;

fn list(entries: &[(u16, u16, u32)]) -> Vec<Entry> {
    entries.iter().map(|&(tag, perm, id)| Entry { tag, perm, id }).collect()
}

const IMAGE: [(u16, u16, u32); 5] = [
    (posix_acl::ACL_USER_OBJ, RWX, posix_acl::UNDEFINED_ID),
    (posix_acl::ACL_GROUP_OBJ, RWX, posix_acl::UNDEFINED_ID),
    (posix_acl::ACL_GROUP, RWX, DB_GROUP),
    (posix_acl::ACL_MASK, RWX, posix_acl::UNDEFINED_ID),
    (posix_acl::ACL_OTHER, NONE, posix_acl::UNDEFINED_ID),
];

/// The credentials of a task without a capability.
fn task(fsuid: u32, fsgid: u32) -> Cred {
    let mut cred = Cred::new_init();
    cred.uid = fsuid;
    cred.euid = fsuid;
    cred.fsuid = fsuid;
    cred.gid = fsgid;
    cred.egid = fsgid;
    cred.fsgid = fsgid;
    cred.cap_effective = crate::security::capability::Cap::EMPTY;
    cred.cap_permitted = crate::security::capability::Cap::EMPTY;
    cred
}

/// The inode of a path; the last name of the path is not followed, so
/// a link is the link itself.
fn inode_at(path: &str) -> Option<Arc<Inode>> {
    crate::fs::vfs::path_lookup(path, crate::fs::vfs::LOOKUP_NOFOLLOW)
        .ok()
        .and_then(|found| found.inode)
}

fn mode_of(path: &str) -> u32 {
    let Some(inode) = inode_at(path) else { return 0 };
    let mut stat = crate::fs::Stat::default();
    if inode.op_getattr(&mut stat) != 0 {
        return 0;
    }
    stat.st_mode as u32
}

/// The value of an attribute, or the error of the call.
fn value_of(inode: &Inode, name: &[u8]) -> Result<Vec<u8>, Errno> {
    let len = xattr::get(inode, name, None)?;
    let mut buf = vec![0u8; len];
    xattr::get(inode, name, Some(&mut buf))?;
    Ok(buf)
}

fn allowed(path: &str, want: u32, who: &Cred) -> bool {
    inode_at(path).map(|inode| generic_permission(&inode, want, who)).unwrap_or(false)
}

/// The verdict of the list, as a string for the report of a failed check.
fn verdict(path: &str, want: u32, who: &Cred) -> &'static str {
    if allowed(path, want, who) {
        "granted"
    } else {
        "refused"
    }
}

pub fn test_posix_acl_vfs() {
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

    match crate::fs::mount::do_mount("none", MP, "tmpfs", 0, None) {
        Ok(()) => test_pass("posix acl: the tmpfs of the test is mounted"),
        Err(e) => {
            test_fail("posix acl: the tmpfs of the test is mounted", &format!("errno {}", -e));
            return;
        }
    }

    // The umask of the task is 027 for the test, to tell the narrowing
    // by the umask from the one by a default list.
    let old_fs = crate::sched::current().and_then(|t| t.fs_arc());
    let fs = old_fs
        .clone()
        .unwrap_or_else(|| alloc::sync::Arc::new(crate::fs::FsStruct::new()));
    if let Some(t) = crate::sched::current() {
        t.set_fs(Some(fs.clone()));
    }
    let old_umask = fs.set_umask(0o027);

    let db_path = format!("{}/db", MP);
    let sub_path = format!("{}/db/sub", MP);
    let file_path = format!("{}/db/a.db", MP);
    let plain_path = format!("{}/plain", MP);
    let link_path = format!("{}/link", MP);
    let default = posix_acl::to_xattr(&list(&IMAGE));

    // ---- the default list of a directory -----------------------------------
    let made = crate::fs::vfs::vfs_mkdir(&db_path, 0o770);
    check!("posix acl: the directory of the database is made",
        made.is_ok() && mode_of(&db_path) == InodeMode::S_IFDIR | 0o750,
        "the mode is {:#o}", mode_of(&db_path));
    let Some(db) = inode_at(&db_path) else {
        test_fail(NAME, "the directory of the database was not found");
        fs.set_umask(old_umask);
        if let Some(t) = crate::sched::current() {
            t.set_fs(old_fs);
        }
        return;
    };
    check!("posix acl: a directory without a list has none",
        xattr::get(&db, posix_acl::XATTR_DEFAULT, None) == Err(Errno::NoData)
            && xattr::get(&db, posix_acl::XATTR_ACCESS, None) == Err(Errno::NoData),
        "a list was found");
    check!("posix acl: the owner sets the default list of its directory",
        xattr::set(&db, posix_acl::XATTR_DEFAULT, &default, 0) == Ok(()),
        "the call is {:?}", xattr::set(&db, posix_acl::XATTR_DEFAULT, &default, 0));
    check!("posix acl: the default list reads back as it was written",
        value_of(&db, posix_acl::XATTR_DEFAULT) == Ok(default.clone()),
        "the list is {:?}", value_of(&db, posix_acl::XATTR_DEFAULT));
    check!("posix acl: the default list does not change the mode",
        mode_of(&db_path) == InodeMode::S_IFDIR | 0o750,
        "the mode is {:#o}", mode_of(&db_path));
    let listed = xattr::list(&db, None).and_then(|len| {
        let mut buf = vec![0u8; len];
        xattr::list(&db, Some(&mut buf))?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    });
    check!("posix acl: listxattr names the list",
        listed == Ok(String::from("system.posix_acl_default\0")),
        "the names are {:?}", listed);
    check!("posix acl: the flags of setxattr play no part in a list",
        xattr::set(&db, posix_acl::XATTR_DEFAULT, &default, xattr::XATTR_CREATE) == Ok(())
            && xattr::set(&db, posix_acl::XATTR_DEFAULT, &default, xattr::XATTR_REPLACE) == Ok(()),
        "the call was refused");

    // ---- what is refused ---------------------------------------------------
    let without_mask = posix_acl::to_xattr(&list(&[
        (posix_acl::ACL_USER_OBJ, RWX, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_GROUP_OBJ, RWX, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_GROUP, RWX, DB_GROUP),
        (posix_acl::ACL_OTHER, NONE, posix_acl::UNDEFINED_ID),
    ]));
    let refused = [
        ("a list that names a group without a mask", posix_acl::XATTR_ACCESS, without_mask, Errno::InvalidArgument),
        ("a value of another version", posix_acl::XATTR_ACCESS, vec![1, 0, 0, 0], Errno::OperationNotSupported),
        ("a value that is not whole entries", posix_acl::XATTR_ACCESS, vec![2, 0, 0, 0, 1], Errno::InvalidArgument),
        ("a name of the namespace that is not a list", b"system.other".as_slice(), vec![0], Errno::OperationNotSupported),
    ];
    for (what, name, value, error) in refused {
        let got = xattr::set(&db, name, &value, 0);
        check!(&format!("posix acl: {} is refused", what),
            got == Err(error),
            "the call is {:?}", got);
    }
    // `ext4_xattr_set_handle`: a name that is not there is ENODATA only
    // with XATTR_REPLACE, and a list is set without the flags.
    check!("posix acl: taking away a list that is not there is nothing",
        xattr::remove(&db, posix_acl::XATTR_ACCESS) == Ok(()),
        "the call is {:?}", xattr::remove(&db, posix_acl::XATTR_ACCESS));

    // ---- a directory made in it --------------------------------------------
    let made = crate::fs::vfs::vfs_mkdir(&sub_path, 0o770);
    check!("posix acl: a directory made in it keeps the mode asked for, the umask apart",
        made.is_ok() && mode_of(&sub_path) == InodeMode::S_IFDIR | 0o770,
        "the mode is {:#o}", mode_of(&sub_path));
    let sub = inode_at(&sub_path);
    check!("posix acl: a directory made in it takes the default list as it is",
        sub.as_ref().map(|i| value_of(i, posix_acl::XATTR_DEFAULT)) == Some(Ok(default.clone())),
        "the list is {:?}", sub.as_ref().map(|i| value_of(i, posix_acl::XATTR_DEFAULT)));
    check!("posix acl: a directory made in it takes the access list of the default one",
        sub.as_ref().map(|i| value_of(i, posix_acl::XATTR_ACCESS)) == Some(Ok(default.clone()))
            && sub.as_ref().map(|i| i.has_acl.load(core::sync::atomic::Ordering::Relaxed)) == Some(true),
        "the list is {:?}", sub.as_ref().map(|i| value_of(i, posix_acl::XATTR_ACCESS)));

    // ---- a file made in it -------------------------------------------------
    let opened = crate::fs::vfs::file_open(&file_path, 0o2 | 0o100 | 0o200, 0o666);
    if let Ok(fd) = opened {
        let _ = crate::fs::close_file_fd(fd);
    }
    check!("posix acl: a file made in it is narrowed to the default list, the umask apart",
        opened.is_ok() && mode_of(&file_path) == InodeMode::S_IFREG | 0o660,
        "the mode is {:#o}", mode_of(&file_path));
    let file = inode_at(&file_path);
    let file_list = posix_acl::to_xattr(&list(&[
        (posix_acl::ACL_USER_OBJ, RW, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_GROUP_OBJ, RWX, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_GROUP, RWX, DB_GROUP),
        (posix_acl::ACL_MASK, RW, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_OTHER, NONE, posix_acl::UNDEFINED_ID),
    ]));
    check!("posix acl: a file made in it takes the access list alone",
        file.as_ref().map(|i| value_of(i, posix_acl::XATTR_ACCESS)) == Some(Ok(file_list.clone()))
            && file.as_ref().map(|i| value_of(i, posix_acl::XATTR_DEFAULT)) == Some(Err(Errno::NoData)),
        "the list is {:?}", file.as_ref().map(|i| value_of(i, posix_acl::XATTR_ACCESS)));

    // ---- what a task is granted --------------------------------------------
    let in_group = task(OTHER_TASK, DB_GROUP);
    let nobody = task(OTHER_TASK, OTHER_TASK);
    let of_inode_group = task(OTHER_TASK, 0);
    check!("posix acl: a group the list names reads the file and writes it through the mask",
        allowed(&file_path, MAY_READ | MAY_WRITE, &in_group)
            && !allowed(&file_path, MAY_EXEC, &in_group),
        "the write is {}", verdict(&file_path, MAY_WRITE, &in_group));
    check!("posix acl: a task that no entry names gets nothing from a file the list shuts",
        !allowed(&file_path, MAY_READ, &nobody),
        "the read is {}", verdict(&file_path, MAY_READ, &nobody));
    check!("posix acl: the group of the inode is named by its own entry, under the mask",
        allowed(&file_path, MAY_READ | MAY_WRITE, &of_inode_group)
            && !allowed(&file_path, MAY_EXEC, &of_inode_group),
        "the search is {}", verdict(&file_path, MAY_EXEC, &of_inode_group));

    // ---- a list that says more than the bits of the group ------------------
    let open_list = posix_acl::to_xattr(&list(&[
        (posix_acl::ACL_USER_OBJ, RWX, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_GROUP_OBJ, RWX, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_GROUP, RX, DB_GROUP),
        (posix_acl::ACL_MASK, RWX, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_OTHER, R, posix_acl::UNDEFINED_ID),
    ]));
    check!("posix acl: the owner sets the access list",
        sub.as_ref().map(|i| xattr::set(i, posix_acl::XATTR_ACCESS, &open_list, 0)) == Some(Ok(())),
        "the call was refused");
    check!("posix acl: the bits of the mode follow the list",
        mode_of(&sub_path) == InodeMode::S_IFDIR | 0o774,
        "the mode is {:#o}", mode_of(&sub_path));
    check!("posix acl: a group the list names gets what its entry says, not the bits of the group",
        allowed(&sub_path, MAY_READ | MAY_EXEC, &in_group) && !allowed(&sub_path, MAY_WRITE, &in_group),
        "the write is {}", verdict(&sub_path, MAY_WRITE, &in_group));
    check!("posix acl: a task that no entry names gets what the entry of the rest says",
        allowed(&sub_path, MAY_READ, &nobody) && !allowed(&sub_path, MAY_WRITE | MAY_EXEC, &nobody),
        "the read is {}", verdict(&sub_path, MAY_READ, &nobody));
    check!("posix acl: the owner is judged by the bits of the owner",
        allowed(&sub_path, MAY_READ | MAY_WRITE | MAY_EXEC, &task(0, 0)),
        "the write is {}", verdict(&sub_path, MAY_WRITE, &task(0, 0)));
    check!("posix acl: a capability comes before the list",
        {
            let mut root = Cred::new_init();
            root.fsuid = OTHER_TASK;
            root.fsgid = OTHER_TASK;
            allowed(&sub_path, MAY_WRITE | MAY_EXEC, &root)
        },
        "the write was refused to a task with the capabilities of the root user");

    // ---- chmod -------------------------------------------------------------
    check!("posix acl: chmod keeps the list in step with the mode",
        crate::fs::vfs::vfs_chmod(&sub_path, 0o700) == Ok(())
            && mode_of(&sub_path) == InodeMode::S_IFDIR | 0o700
            && sub.as_ref().map(|i| value_of(i, posix_acl::XATTR_ACCESS))
                == Some(Ok(posix_acl::to_xattr(&list(&[
                    (posix_acl::ACL_USER_OBJ, RWX, posix_acl::UNDEFINED_ID),
                    (posix_acl::ACL_GROUP_OBJ, RWX, posix_acl::UNDEFINED_ID),
                    (posix_acl::ACL_GROUP, RX, DB_GROUP),
                    (posix_acl::ACL_MASK, NONE, posix_acl::UNDEFINED_ID),
                    (posix_acl::ACL_OTHER, NONE, posix_acl::UNDEFINED_ID),
                ])))),
        "the mode is {:#o} and the list is {:?}",
        mode_of(&sub_path),
        sub.as_ref().map(|i| value_of(i, posix_acl::XATTR_ACCESS)));
    check!("posix acl: the group the list names is shut with the mask",
        !allowed(&sub_path, MAY_READ, &in_group) && !allowed(&sub_path, MAY_READ, &nobody),
        "the read is {}", verdict(&sub_path, MAY_READ, &in_group));

    // ---- a list that says no more than the mode ----------------------------
    let made = crate::fs::vfs::vfs_mkdir(&plain_path, 0o777);
    check!("posix acl: a directory made where no list is gets the umask",
        made.is_ok() && mode_of(&plain_path) == InodeMode::S_IFDIR | 0o750,
        "the mode is {:#o}", mode_of(&plain_path));
    let plain = inode_at(&plain_path);
    let same_as_mode = posix_acl::to_xattr(&list(&[
        (posix_acl::ACL_USER_OBJ, RWX, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_GROUP_OBJ, RX, posix_acl::UNDEFINED_ID),
        (posix_acl::ACL_OTHER, RX, posix_acl::UNDEFINED_ID),
    ]));
    check!("posix acl: a list that says no more than the bits of the mode is not kept",
        plain.as_ref().map(|i| xattr::set(i, posix_acl::XATTR_ACCESS, &same_as_mode, 0)) == Some(Ok(()))
            && plain.as_ref().map(|i| value_of(i, posix_acl::XATTR_ACCESS)) == Some(Err(Errno::NoData))
            && plain.as_ref().map(|i| i.has_acl.load(core::sync::atomic::Ordering::Relaxed)) == Some(false),
        "the list is {:?}", plain.as_ref().map(|i| value_of(i, posix_acl::XATTR_ACCESS)));
    check!("posix acl: the bits of the mode become those of that list",
        mode_of(&plain_path) == InodeMode::S_IFDIR | 0o755,
        "the mode is {:#o}", mode_of(&plain_path));

    // ---- a file takes no default list, a link no list ----------------------
    check!("posix acl: a file takes no default list",
        file.as_ref().map(|i| xattr::set(i, posix_acl::XATTR_DEFAULT, &default, 0))
            == Some(Err(Errno::PermissionDenied)),
        "the call was not refused");
    check!("posix acl: to take the default list from a file is nothing",
        file.as_ref().map(|i| xattr::remove(i, posix_acl::XATTR_DEFAULT)) == Some(Ok(())),
        "the call was refused");
    let linked = crate::fs::vfs::vfs_symlink(&link_path, "db");
    let link = inode_at(link_path.as_str());
    check!("posix acl: a link has no list to read",
        linked.is_ok()
            && link.as_ref().map(|i| xattr::get(i, posix_acl::XATTR_ACCESS, None))
                == Some(Err(Errno::OperationNotSupported)),
        "the call is {:?}", link.as_ref().map(|i| xattr::get(i, posix_acl::XATTR_ACCESS, None)));

    // ---- taking the list away ----------------------------------------------
    check!("posix acl: taking the access list away leaves the bits of the mode",
        sub.as_ref().map(|i| xattr::remove(i, posix_acl::XATTR_ACCESS)) == Some(Ok(()))
            && sub.as_ref().map(|i| value_of(i, posix_acl::XATTR_ACCESS)) == Some(Err(Errno::NoData))
            && sub.as_ref().map(|i| i.has_acl.load(core::sync::atomic::Ordering::Relaxed)) == Some(false)
            && mode_of(&sub_path) == InodeMode::S_IFDIR | 0o700,
        "the mode is {:#o}", mode_of(&sub_path));

    fs.set_umask(old_umask);
    if let Some(t) = crate::sched::current() {
        t.set_fs(old_fs);
    }
}
