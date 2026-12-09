//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! ext4 owner ids above 65535 (tests/ext4_owner_ids.rs).
//!
//! The on-disk inode keeps the owner id and the group id in two 16-bit
//! halves each: `i_uid`/`i_gid`, and `l_i_uid_high`/`l_i_gid_high` in
//! osd2 (bytes 4..8 of it, offsets 120..124 of the inode). Only the low
//! halves were read and written. A directory owned by 20010013, the id of
//! the launcher application on the OpenHarmony image, then reported the
//! owner 21533 (20010013 mod 65536): the application was refused access
//! to its own 0700 directories and started about four times out of five
//! with an empty home screen.
//!
//! The first part runs on the field conversions and on the bytes of two
//! inodes of that image. The second part works on the root filesystem:
//! chown to such an id, read the inode table slot back, and create a
//! file as a task that has such an id.

use alloc::format;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::fs::ext4::inode::{Ext4Inode, Ext4InodeOnDisk};
use crate::fs::ext4::Ext4FileSystem;
use crate::fs::{file_close, file_mkdir, file_open, file_unlink, file_rmdir, FileFlags};
use crate::fs::vfs::path_lookup;

const DIR: &str = "/owner_id_test";
const FILE: &str = "/owner_id_test/owned";
const MADE: &str = "/owner_id_test/made";
const NAME: &str = "ext4 owner ids above 65535";

/// 0x0131_541d. The low half alone is 21533.
const APP_ID: u32 = 20010013;
const HALVES: [u8; 4] = [0x31, 0x01, 0x31, 0x01];

/// Offset of `l_i_uid_high` in the inode; `l_i_gid_high` follows it.
const UID_HIGH: usize = 0x78;

/// The first 128 bytes of inode 524669 of the image the bug was found
/// on: /data/app/el1/100/base/com.ohos.launcher, a 0700 directory whose
/// owner and group are 20010013.
const LAUNCHER_DIR: [u8; 128] = [
    0xc0, 0x41, 0x1d, 0x54, 0x00, 0x10, 0x00, 0x00, 0x55, 0x5e, 0xaf, 0x6a, 0x59, 0x5e, 0xaf, 0x6a,
    0x59, 0x5e, 0xaf, 0x6a, 0x00, 0x00, 0x00, 0x00, 0x1d, 0x54, 0x05, 0x00, 0x08, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x08, 0x00, 0x08, 0x00, 0x00, 0x00, 0x0a, 0xf3, 0x01, 0x00, 0x04, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xad, 0x21, 0x20, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x78, 0xf7, 0x44, 0xf9, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x31, 0x01, 0x31, 0x01, 0x97, 0x5f, 0x00, 0x00,
];

/// The first 128 bytes of inode 524670 of the same image: a file in that
/// directory, owner 20010013, group 3099.
const LAUNCHER_FILE: [u8; 128] = [
    0xf9, 0x45, 0x1d, 0x54, 0x00, 0x10, 0x00, 0x00, 0x55, 0x5e, 0xaf, 0x6a, 0x55, 0x5e, 0xaf, 0x6a,
    0x55, 0x5e, 0xaf, 0x6a, 0x00, 0x00, 0x00, 0x00, 0x1b, 0x0c, 0x02, 0x00, 0x08, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x08, 0x00, 0x04, 0x00, 0x00, 0x00, 0x0a, 0xf3, 0x01, 0x00, 0x04, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xae, 0x21, 0x20, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x41, 0x05, 0x08, 0xfc, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x31, 0x01, 0x00, 0x00, 0x84, 0x3e, 0x00, 0x00,
];

fn from_bytes(bytes: &[u8; 128]) -> Ext4InodeOnDisk {
    let mut disk = Ext4InodeOnDisk::default();
    crate::safety::bytes::bytes_of_mut(&mut disk)[..128].copy_from_slice(bytes);
    disk
}

/// The first 128 bytes of the inode table slot of `ino`, read from the
/// buffer cache: no field parsing on the way.
fn slot(fs: &Ext4FileSystem, ino: u32) -> Option<Vec<u8>> {
    let block = crate::fs::ext4::inode::inode_table_block_of(fs, ino)?;
    let per_block = fs.block_size / fs.inode_size as u32;
    let index = (ino - 1) % fs.inodes_per_group;
    let offset = ((index % per_block) * fs.inode_size as u32) as usize;
    let bh = crate::fs::bio::bread(fs.device, block)?;
    let bytes = crate::fs::bio::bh_data(&bh)[offset..offset + 128].to_vec();
    crate::fs::bio::brelse(bh);
    Some(bytes)
}

fn remove_test_files() {
    let _ = file_unlink(MADE);
    let _ = file_unlink(FILE);
    let _ = file_rmdir(DIR);
}

pub fn test_ext4_owner_ids() {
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

    // ---- the two halves of a stored id -----------------------------------
    let mut disk = Ext4InodeOnDisk::default();
    disk.osd2 = [0xaa; 12];
    disk.set_uid(APP_ID);
    disk.set_gid(APP_ID);
    check!("owner ids: low halves stored",
        disk.i_uid == 0x541d && disk.i_gid == 0x541d,
        "i_uid {:#x} i_gid {:#x}", disk.i_uid, disk.i_gid);
    check!("owner ids: high halves stored",
        disk.osd2[4..8] == HALVES,
        "osd2[4..8] {:02x?}", &disk.osd2[4..8]);
    check!("owner ids: the other osd2 fields are not touched",
        disk.osd2[..4] == [0xaa; 4] && disk.osd2[8..] == [0xaa; 4],
        "osd2 {:02x?}", &disk.osd2);
    check!("owner ids: read back as one id",
        disk.uid() == APP_ID && disk.gid() == APP_ID,
        "uid {} gid {}", disk.uid(), disk.gid());
    disk.set_uid(1000);
    disk.set_gid(1000);
    check!("owner ids: an id below 65536 leaves the high halves zero",
        disk.osd2[4..8] == [0; 4] && disk.uid() == 1000 && disk.gid() == 1000,
        "osd2[4..8] {:02x?} uid {} gid {}", &disk.osd2[4..8], disk.uid(), disk.gid());
    disk.set_uid(u32::MAX);
    check!("owner ids: the largest id",
        disk.i_uid == 0xffff && disk.osd2[4..6] == [0xff, 0xff] && disk.uid() == u32::MAX,
        "i_uid {:#x} osd2[4..6] {:02x?} uid {}", disk.i_uid, &disk.osd2[4..6], disk.uid());

    // ---- the in-memory form ----------------------------------------------
    let mut mem = Ext4Inode::from_disk(&Ext4InodeOnDisk::default(), 0);
    mem.uid = APP_ID;
    mem.gid = APP_ID;
    let written = mem.to_on_disk();
    check!("owner ids: the in-memory inode keeps the whole id",
        mem.uid == APP_ID && mem.gid == APP_ID,
        "uid {} gid {}", mem.uid, mem.gid);
    check!("owner ids: the in-memory inode is written in both halves",
        written.i_uid == 0x541d && written.osd2[4..8] == HALVES,
        "i_uid {:#x} osd2[4..8] {:02x?}", written.i_uid, &written.osd2[4..8]);

    // ---- bytes of two inodes of the image --------------------------------
    let dir = from_bytes(&LAUNCHER_DIR);
    check!("owner ids: the launcher directory of the image is owned by 20010013",
        dir.uid() == APP_ID && dir.gid() == APP_ID,
        "uid {} gid {}", dir.uid(), dir.gid());
    let file = from_bytes(&LAUNCHER_FILE);
    check!("owner ids: a file of that directory has the group 3099 and a zero high half",
        file.uid() == APP_ID && file.gid() == 3099,
        "uid {} gid {}", file.uid(), file.gid());
    let dir_mem = Ext4Inode::from_disk(&dir, 524669);
    check!("owner ids: the launcher directory parsed into the in-memory form",
        dir_mem.uid == APP_ID && dir_mem.gid == APP_ID,
        "uid {} gid {}", dir_mem.uid, dir_mem.gid);

    // ---- on the root filesystem ------------------------------------------
    remove_test_files();
    let Some(fs) = path_lookup("/", 0)
        .ok()
        .and_then(|root| root.inode)
        .and_then(|root| crate::fs::ext4::get_ext4_fs_from_inode(&root).ok())
    else {
        test_skip(NAME, "rootfs is not ext4");
        return;
    };

    const CREATE: u32 = FileFlags::O_WRONLY | FileFlags::O_CREAT | FileFlags::O_TRUNC;
    let opened = file_mkdir(DIR, 0o755)
        .and_then(|()| file_open(FILE, CREATE, 0o644))
        .map(|fd| file_close(fd));
    let lookup = fs.lookup_path(FILE);
    let ino = match (opened, lookup) {
        (Ok(Ok(())), Ok((ino, _))) => ino,
        (Err(e), _) | (_, Err(e)) => {
            test_fail(NAME, &format!("create the test file: {}", e));
            remove_test_files();
            return;
        }
        (Ok(Err(e)), _) => {
            test_fail(NAME, &format!("close the test file: {}", e));
            remove_test_files();
            return;
        }
    };

    // chown to the id of the application.
    if let Err(e) = crate::fs::vfs::vfs_chown(FILE, APP_ID, APP_ID, false) {
        test_fail(NAME, &format!("chown: {}", e));
        remove_test_files();
        return;
    }
    match slot(fs, ino) {
        Some(raw) => check!("owner ids: chown writes both halves to the inode table",
            raw[UID_HIGH..UID_HIGH + 4] == HALVES && raw[0x18..0x1a] == [0x1d, 0x54],
            "i_gid {:02x?} bytes 0x78..0x7c {:02x?}", &raw[0x18..0x1a], &raw[UID_HIGH..UID_HIGH + 4]),
        None => test_fail(NAME, "the inode table slot of the test file was not found"),
    }
    match fs.read_inode(ino) {
        Ok(read) => check!("owner ids: the inode read back reports the whole id",
            read.uid == APP_ID && read.gid == APP_ID,
            "uid {} gid {}", read.uid, read.gid),
        Err(e) => test_fail(NAME, &format!("read_inode: {}", e)),
    }
    let cached = path_lookup(FILE, 0)
        .ok()
        .and_then(|p| p.inode)
        .map(|i| (i.uid.load(Ordering::Relaxed), i.gid.load(Ordering::Relaxed)));
    check!("owner ids: the cached inode reports the whole id",
        cached == Some((APP_ID, APP_ID)),
        "uid and gid {:?}", cached);

    // A file created by a task whose filesystem ids are that large. The
    // reference to the current task is taken, changed and dropped before
    // the create: the file operations take that reference themselves. A
    // reference kept across them is wrong (nothing else may reach the
    // task through it while it lives), and the compiler is free to drop
    // the change: the first form of this test kept it, read its own
    // value back, and the file came out owned by 0.
    let saved = crate::sched::current().map(|task| {
        let saved = (task.cred().fsuid, task.cred().fsgid);
        task.cred_mut().fsuid = APP_ID;
        task.cred_mut().fsgid = APP_ID;
        saved
    });
    let set = crate::sched::current().map(|task| (task.cred().fsuid, task.cred().fsgid));
    // The allocator on its own: the ids it gives a fresh inode.
    let direct = fs.lookup_path(DIR).map(|(dir, _)| dir).and_then(|dir| {
        crate::fs::ext4::namei::ext4_new_inode(fs, dir, 0o100600, b"probe").map(|(probe, fresh)| {
            let _ = crate::fs::ext4::namei::free_inode(fs, probe);
            (fresh.uid(), fresh.gid())
        })
    });
    let opened = file_open(MADE, CREATE | FileFlags::O_EXCL, 0o600).map(|fd| file_close(fd));
    let made = fs.lookup_path(MADE);
    if let Some(saved) = saved {
        if let Some(task) = crate::sched::current() {
            task.cred_mut().fsuid = saved.0;
            task.cred_mut().fsgid = saved.1;
        }
    }

    check!("owner ids: the ids of the creating task were changed",
        set == Some((APP_ID, APP_ID)),
        "read back {:?}", set);
    check!("owner ids: the allocator gives a fresh inode the whole id",
        direct == Ok((APP_ID, APP_ID)),
        "ids {:?}", direct);
    match (opened, made) {
        (Ok(Ok(())), Ok((made_ino, made_inode))) => {
            check!("owner ids: a new file takes the whole id of its creator",
                made_inode.uid == APP_ID && made_inode.gid == APP_ID,
                "uid {} gid {}", made_inode.uid, made_inode.gid);
            match slot(fs, made_ino) {
                Some(raw) => check!("owner ids: the new file's inode table slot has both halves",
                    raw[UID_HIGH..UID_HIGH + 4] == HALVES,
                    "bytes 0x78..0x7c {:02x?}", &raw[UID_HIGH..UID_HIGH + 4]),
                None => test_fail(NAME, "the inode table slot of the new file was not found"),
            }
        }
        (Err(e), _) | (_, Err(e)) => {
            test_fail(NAME, &format!("create a file as owner {}: {}", APP_ID, e))
        }
        (Ok(Err(e)), _) => test_fail(NAME, &format!("close the new file: {}", e)),
    }
    let restored = crate::sched::current().map(|task| (task.cred().fsuid, task.cred().fsgid));
    check!("owner ids: the ids of the task are as they were",
        restored == saved,
        "saved {:?} read back {:?}", saved, restored);

    remove_test_files();
}
