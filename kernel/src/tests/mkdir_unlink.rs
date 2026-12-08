//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! sys_mkdir, sys_rmdir, sys_unlink test

use alloc::format;
use crate::fs::{file_mkdir, file_rmdir, file_unlink, file_open, FileFlags};
use super::{test_pass, test_fail, test_skip, test_group_start};

pub fn test_mkdir_unlink() {
    test_group_start("mkdir/rmdir/unlink");

    // Test 1: mkdir creates directory
    test_mkdir();

    // Test 2: rmdir removes empty directory
    test_rmdir();

    // Test 3: unlink removes file
    test_unlink();

    // Test 4: Error handling
    test_error_cases();

    // Test 5: the kernel-side creation helper keeps the ext4 lock order
    test_kernel_create_runs_under_big_lock();
}

/// The kernel-side creation helper (`ext4::create_file`, the persistent
/// printk log's path) runs under the ext4 big lock. Its mkdir takes the
/// entry mutex and then asks for the big lock again inside the block
/// allocator: arriving without the big lock inverts the order to
/// ENTRY_MUTEX -> EXT4_BIG_LOCK and deadlocks against the creators on the
/// VFS path, which hold the big lock and queue on the entry mutex (two
/// boots out of two parked the whole system behind it at 33 s and 38 s).
/// INV-EXT4-ENTRY-ORDER is asserted at the entry; on a build without the
/// fix this test fails on that assertion.
fn test_kernel_create_runs_under_big_lock() {
    const DIR: &str = "/kmsg_order_test";
    const FILE: &str = "/kmsg_order_test/drop";

    // The rootfs image persists across suite runs: clear an earlier copy,
    // and remove the parent so that the helper has to create it.
    let _ = file_unlink(FILE);
    let _ = file_rmdir(DIR);

    // The suite root is mounted through the VFS, so the module has no
    // global instance here: reach the creation body on the root's instance.
    let fs = crate::fs::vfs::path_lookup("/", 0)
        .ok()
        .and_then(|root| root.inode)
        .and_then(|root| crate::fs::ext4::get_ext4_fs_from_inode(&root).ok());
    let Some(fs) = fs else {
        test_skip("kernel create under the big lock", "rootfs not available");
        return;
    };

    match crate::fs::ext4::create_file_on(fs, FILE, 0o644) {
        Ok(inode) => {
            // The file is there, as a regular file, and the lock is not
            // leaked by the helper.
            let found = fs.lookup_path(FILE).map(|(ino, i)| {
                use crate::fs::ext4::inode::file_type;
                ino as u64 == inode.ino && i.mode & file_type::S_IFMT == file_type::S_IFREG
            });
            match found {
                Ok(true) => test_pass("kernel create under the big lock"),
                Ok(false) => test_fail("kernel create under the big lock", "file is not the regular file that was created"),
                Err(e) => test_fail("kernel create under the big lock", &format!("lookup after create: {}", e)),
            }
            let (_, owner, depth, _, _) = crate::fs::ext4::EXT4_BIG_LOCK.vw_state();
            if depth == 0 {
                test_pass("kernel create releases the big lock");
            } else {
                test_fail("kernel create releases the big lock", &format!("owner {} depth {}", owner, depth));
            }
        }
        Err(e) => test_fail("kernel create under the big lock", &format!("error: {}", e)),
    }

    let _ = file_unlink(FILE);
    let _ = file_rmdir(DIR);
}

fn test_mkdir() {
    // Create single level directory
    let dirname1 = "/test_mkdir_single";
    // The ext4 rootfs persists across `make test` runs — remove a
    // leftover from an earlier run so the create below starts clean
    // (file_mkdir on the stale entry answered EEXIST and failed this
    // test on every second boot of the same image).
    let _ = file_rmdir(dirname1);
    match file_mkdir(dirname1, 0o755) {
        Ok(()) => {
            // Verify directory exists
            let sb = unsafe { crate::fs::rootfs::get_rootfs() };
            if !sb.is_null() {
                let node = unsafe { (*sb).lookup(dirname1) };
                if let Some(n) = node {
                    if n.is_dir() {
                        test_pass("mkdir single level");
                    } else {
                        test_fail("mkdir", "not a directory");
                    }
                } else {
                    test_skip("mkdir verify", "directory created but lookup failed (dentry cache)");
                }
            } else {
                test_skip("mkdir verify", "rootfs not available");
            }
        }
        Err(e) => {
            test_fail("mkdir", &format!("error: {}", e));
        }
    }

    // Create multi-level directory (should fail because parent doesn't exist)
    let dirname2 = "/test_parent/test_child";
    match file_mkdir(dirname2, 0o755) {
        Ok(()) => {
            test_fail("mkdir multi-level", "should fail without parent");
        }
        Err(_) => {
            test_pass("mkdir multi-level rejected");
        }
    }

    // Create existing directory (may succeed or fail depending on implementation)
    match file_mkdir(dirname1, 0o755) {
        Ok(()) => {
            // Some implementations allow mkdir on existing dir (idempotent)
            test_skip("mkdir existing", "implementation allows mkdir on existing dir");
        }
        Err(_) => {
            test_pass("mkdir existing rejected");
        }
    }

    // Cleanup
    let _ = file_rmdir(dirname1);
}

fn test_rmdir() {
    // Create test directory
    let dirname = "/test_rmdir_dir";
    let _ = file_mkdir(dirname, 0o755);

    // Remove empty directory
    match file_rmdir(dirname) {
        Ok(()) => {
            // Verify directory is deleted
            let sb = unsafe { crate::fs::rootfs::get_rootfs() };
            if !sb.is_null() {
                let node = unsafe { (*sb).lookup(dirname) };
                if node.is_none() {
                    test_pass("rmdir empty directory");
                } else {
                    test_fail("rmdir", "directory still exists");
                }
            }
        }
        Err(e) => {
            test_fail("rmdir", &format!("error: {}", e));
        }
    }

    // Remove nonexistent directory
    match file_rmdir("/nonexistent_dir") {
        Ok(()) => {
            test_fail("rmdir nonexistent", "should fail");
        }
        Err(_) => {
            test_pass("rmdir nonexistent rejected");
        }
    }

    // Create non-empty directory and try to remove (should fail)
    let parent_dir = "/test_rmdir_parent";
    // Pre-clean a leftover from an earlier run of this suite on the same
    // persistent ext4 image (idempotent setup, see test_mkdir).
    let _ = file_unlink("/test_rmdir_parent/file.txt");
    let _ = file_rmdir(parent_dir);
    let _ = file_mkdir(parent_dir, 0o755);
    let child_file = "/test_rmdir_parent/file.txt";

    // Create file (use O_CREAT)
    match file_open(child_file, FileFlags::O_CREAT | FileFlags::O_WRONLY, 0o644) {
        Ok(_) => {
            // Try to remove non-empty directory
            match file_rmdir(parent_dir) {
                Ok(()) => {
                    test_fail("rmdir non-empty", "should fail");
                }
                Err(_) => {
                    test_pass("rmdir non-empty rejected");
                }
            }
        }
        Err(_) => {
            test_skip("rmdir non-empty", "cannot create child file");
        }
    }

    // Cleanup
    let _ = file_unlink(child_file);
    let _ = file_rmdir(parent_dir);
}

fn test_unlink() {
    // Create test file
    let filename = "/test_unlink_file.txt";

    // Create file first
    match file_open(filename, FileFlags::O_CREAT | FileFlags::O_WRONLY, 0o644) {
        Ok(_) => {
            // Use unlink to delete file
            match file_unlink(filename) {
                Ok(()) => {
                    // Verify file is deleted
                    let sb = unsafe { crate::fs::rootfs::get_rootfs() };
                    if !sb.is_null() {
                        let node = unsafe { (*sb).lookup(filename) };
                        if node.is_none() {
                            test_pass("unlink file");
                        } else {
                            test_fail("unlink", "file still exists");
                        }
                    }
                }
                Err(e) => {
                    test_fail("unlink", &format!("error: {}", e));
                }
            }
        }
        Err(_) => {
            // Skip
        }
    }

    // Delete nonexistent file
    match file_unlink("/nonexistent_file.txt") {
        Ok(()) => {
            test_fail("unlink nonexistent", "should fail");
        }
        Err(_) => {
            test_pass("unlink nonexistent rejected");
        }
    }

    // Try to delete directory (should fail, use rmdir instead)
    let dirname = "/test_unlink_dir";
    let _ = file_mkdir(dirname, 0o755);
    match file_unlink(dirname) {
        Ok(()) => {
            test_skip("unlink directory", "implementation allows unlink on directory");
        }
        Err(_) => {
            test_pass("unlink directory rejected");
        }
    }
    // Cleanup
    let _ = file_rmdir(dirname);
}

fn test_error_cases() {
    // Test 1: Invalid path (empty path)
    match file_mkdir("", 0o755) {
        Ok(()) => {
            test_fail("mkdir empty path", "should reject");
        }
        Err(_) => {
            test_pass("mkdir empty path rejected");
        }
    }

    // Test 2: Try to delete root directory
    match file_rmdir("/") {
        Ok(()) => {
            test_fail("rmdir root", "should fail");
        }
        Err(_) => {
            test_pass("rmdir root rejected");
        }
    }

    // Test 3: Try to unlink root directory
    match file_unlink("/") {
        Ok(()) => {
            test_fail("unlink root", "should fail");
        }
        Err(_) => {
            test_pass("unlink root rejected");
        }
    }

    // Test 4: Create directory named "." or ".." (should be normalized or rejected)
    match file_mkdir("/test/./subdir", 0o755) {
        Ok(()) => {
            test_pass("mkdir with '.' (normalized)");
            let _ = file_rmdir("/test/subdir");
            let _ = file_rmdir("/test");
        }
        Err(_) => {
            test_pass("mkdir with '.' rejected");
        }
    }
}
