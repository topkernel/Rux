//! The live-instance registry of ext4 resolves every registered instance.
//!
//! The page cache names a file by `(fs_id, ino)` and, for ext4, `fs_id` is
//! the instance pointer; the sync(2) paths turn it back into the instance
//! through this registry. Until 2026-12-17 the registry had eight rows and
//! refused the ninth instance of a boot: every freshly formatted loop image
//! that is mounted takes a row and the rows are never given up, so eleven
//! of the eighteen chunks of one run of the LTP list ran their later
//! device-mounting tests on filesystems a sync(2) could not fully reach.

use crate::drivers::blkdev::GenDisk;
use crate::fs::ext4::{
    Ext4FileSystem, ext4_instance_from_id, ext4_instance_register, ext4_instance_unregister,
};

use super::{test_fail, test_group_start, test_pass};

/// More than the eight rows the table used to have.
const INSTANCES: usize = 12;

fn check_is(name: &str, holds: bool) {
    if holds {
        test_pass(name);
    } else {
        test_fail(name, "assertion failed");
    }
}

pub fn test_ext4_instance_registry() {
    test_group_start("ext4 instance registry");

    // A disk handle for the instances; it is never submitted to.
    let disk: &'static GenDisk =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(GenDisk::new("rge9", 253, 1, 512, None)));
    let mut ids = [0u64; INSTANCES];
    for slot in ids.iter_mut() {
        let fs: &'static mut Ext4FileSystem =
            alloc::boxed::Box::leak(alloc::boxed::Box::new(Ext4FileSystem::new(disk)));
        let ptr = fs as *mut Ext4FileSystem;
        ext4_instance_register(ptr);
        *slot = ptr as u64;
    }
    for (i, id) in ids.iter().enumerate() {
        check_is(
            &alloc::format!("instance {} of the boot resolves to itself", i + 1),
            ext4_instance_from_id(*id)
                .is_some_and(|fs| fs as *const Ext4FileSystem as u64 == *id),
        );
    }

    // Nothing that is not a registered instance resolves.
    ext4_instance_register(core::ptr::null_mut());
    check_is("the null pointer is no instance", ext4_instance_from_id(0).is_none());
    check_is("an unknown id resolves to nothing", ext4_instance_from_id(1).is_none());

    // An instance leaves only when it is unregistered, and only it leaves.
    let ninth = ids[8] as *mut Ext4FileSystem;
    ext4_instance_register(ninth);
    ext4_instance_unregister(ninth);
    check_is("an unregistered instance resolves to nothing", ext4_instance_from_id(ids[8]).is_none());
    check_is(
        "unregistering twice is harmless",
        ext4_instance_unregister(ninth) == (),
    );
    for (i, id) in ids.iter().enumerate() {
        if i != 8 {
            check_is(
                &alloc::format!("instance {} is still registered", i + 1),
                ext4_instance_from_id(*id).is_some(),
            );
        }
    }

    for id in ids {
        ext4_instance_unregister(id as *mut Ext4FileSystem);
    }
    check_is("the unregistered instances resolve to nothing", ids.iter().all(|id| ext4_instance_from_id(*id).is_none()));
}
