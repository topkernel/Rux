//! Writeback of a file after inode cache pressure.
//!
//! A buffered write keeps the bytes in page-cache pages and the new
//! file size in the VFS inode; the on-disk inode gets both when
//! writeback runs, and writeback finds the inode through the inode
//! cache. This test writes a file, closes it, puts the cache under the
//! pressure of a system start (more arrivals than buckets, so every
//! bucket sees collisions), runs the system-wide writeback, drops the
//! cached pages and reads the file back from the disk.
//!
//! Before INV-ICACHE-IDENTITY the colliding arrivals dropped the file's
//! inode from the cache although its dentry still held it. Writeback
//! built a second VFS inode and wrote the blocks through that one, and
//! the open by path got the first object back: no extent in its cached
//! block map, the file read as a hole (1000 of 1000 bytes zero, with
//! the right bytes on the disk).

use alloc::format;
use alloc::sync::Arc;
use crate::fs::inode::IArc;
use alloc::vec;
use crate::fs::{file_close, file_mkdir, file_open, file_rmdir, file_unlink, FileFlags};
use crate::fs::vfs::{file_read, file_write};
use super::{test_fail, test_group_start, test_pass, test_skip};

const DIR: &str = "/wb_evict_test";
const FILE: &str = "/wb_evict_test/dirty";
const LEN: usize = 1000;
const NAME: &str = "writeback after inode cache pressure";
const IDENTITY: &str = "held inode stays in the inode cache under pressure";

fn pattern(buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = (i * 7 + 13) as u8;
    }
}

pub fn test_writeback_after_icache_eviction() {
    test_group_start("writeback after inode cache pressure");

    let _ = file_unlink(FILE);
    let _ = file_rmdir(DIR);
    if let Err(e) = file_mkdir(DIR, 0o755) {
        test_fail(NAME, &format!("mkdir: {}", e));
        return;
    }

    let Some(fs) = crate::fs::vfs::path_lookup("/", 0)
        .ok()
        .and_then(|root| root.inode)
        .and_then(|root| crate::fs::ext4::get_ext4_fs_from_inode(&root).ok())
    else {
        test_skip(NAME, "rootfs not available");
        let _ = file_rmdir(DIR);
        return;
    };
    let fs_id = fs as *const crate::fs::ext4::Ext4FileSystem as u64;

    // Write and close: the bytes are dirty pages, the size lives in the
    // VFS inode.
    let fd = match file_open(
        FILE,
        FileFlags::O_WRONLY | FileFlags::O_CREAT | FileFlags::O_TRUNC,
        0o644,
    ) {
        Ok(fd) => fd,
        Err(e) => {
            test_fail(NAME, &format!("open: {}", e));
            let _ = file_rmdir(DIR);
            return;
        }
    };
    let mut data = vec![0u8; LEN];
    pattern(&mut data);
    let wrote = file_write(fd, &data, LEN);
    let _ = file_close(fd);
    if wrote != Ok(LEN) {
        test_fail(NAME, &format!("write: {:?}", wrote));
        let _ = file_unlink(FILE);
        let _ = file_rmdir(DIR);
        return;
    }
    let ino = match fs.lookup_path(FILE) {
        Ok((ino, _)) => ino as u64,
        Err(e) => {
            test_fail(NAME, &format!("lookup: {}", e));
            return;
        }
    };

    // Inode cache pressure: more arrivals than buckets. The file's inode
    // is held by its dentry, so it stays the one object of that on-disk
    // inode (INV-ICACHE-IDENTITY). The arrivals are removed afterwards.
    const DUMMY_BASE: u64 = 1_000_000_000;
    let mode = crate::fs::inode::InodeMode::new(crate::fs::inode::InodeMode::S_IFREG | 0o600);
    let dummies = crate::fs::inode::icache_capacity() + 1100;
    for k in 0..dummies {
        crate::fs::inode::icache_add(IArc::new(crate::fs::inode::Inode::new(
            DUMMY_BASE + k as u64,
            mode,
        )));
    }
    let cached = crate::fs::inode::icache_lookup(ino, fs_id).is_some();
    for k in 0..dummies {
        crate::fs::inode::icache_remove(DUMMY_BASE + k as u64, 0);
    }
    if !cached {
        test_fail(IDENTITY, "the file's inode left the cache while its dentry holds it");
        let _ = file_unlink(FILE);
        let _ = file_rmdir(DIR);
        return;
    }
    test_pass(IDENTITY);

    // The system-wide writeback, as sync(2) runs it.
    let targets = crate::fs::page_cache::get_page_cache().flush_all_dirty();

    // Drop whatever is cached for the file, then read it back: the bytes
    // now come from the disk, through the inode an open by path finds.
    let evicted = crate::fs::page_cache::get_page_cache().evict_clean_inode(fs_id, ino, 64);
    let mut back = vec![0u8; LEN];
    let read = file_open(FILE, FileFlags::O_RDONLY, 0).map(|fd| {
        let r = file_read(fd, &mut back, LEN);
        let _ = file_close(fd);
        r
    });
    match read {
        Ok(Ok(n)) if n == LEN && back == data => {
            test_pass(NAME);
        }
        Ok(Ok(n)) => {
            let zeros = back.iter().filter(|&&b| b == 0).count();
            test_fail(
                NAME,
                &format!(
                    "read back {} bytes of {}, {} of them zero (flushed targets {}, evicted pages {})",
                    n,
                    LEN,
                    zeros,
                    targets.len(),
                    evicted
                ),
            );
        }
        Ok(Err(e)) => test_fail(NAME, &format!("read back: {}", e)),
        Err(e) => test_fail(NAME, &format!("open for read: {}", e)),
    }

    let _ = file_unlink(FILE);
    let _ = file_rmdir(DIR);
}
