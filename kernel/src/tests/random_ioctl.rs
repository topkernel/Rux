//! Boot-time unit tests of the ioctls of the random device nodes.
//!
//! The reference answers RNDGETENTCNT with the bits its input pool is
//! credited with, the number /proc/sys/kernel/random/entropy_avail
//! shows; the requests that change something ask for CAP_SYS_ADMIN
//! before they read their argument; a request the nodes do not know is
//! EINVAL. LTP ioctl07 compares the two numbers and stopped on the
//! missing request.

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::errno::constants::{EFAULT, EINVAL, EPERM};
use crate::fs::devfs::{rand_file_ioctl, RANDOM_ENTROPY_BITS};
use crate::fs::inode::InodeMode;
use crate::fs::procfs::sysctl::generate_entropy_avail;
use crate::sched;
use crate::security::{capable, Cap, CAP_SYS_ADMIN};
use crate::syscall::io::sys_ioctl;

const GROUP: &str = "random-ioctl";

// Below every arch's user limit and mapped in no address space.
const UNMAPPED: u64 = 0x1_0000_0000;

const RNDGETENTCNT: u64 = 0x8004_5200;
const RNDADDTOENTCNT: u64 = 0x4004_5201;
const RNDADDENTROPY: u64 = 0x4008_5203;
const RNDCLEARPOOL: u64 = 0x5204;
const RNDZAPENTCNT: u64 = 0x5205;
const RNDRESEEDCRNG: u64 = 0x5207;

pub fn test_random_ioctl() {
    test_group_start(GROUP);

    // Two nodes of the family on a tmpfs, opened the way a caller opens
    // them (the registry binds the node to the device's ops by rdev).
    let mp = "/tmp/randomioctl";
    if crate::fs::mount::do_mount("none", mp, "tmpfs", 0, None).is_err() {
        test_skip(GROUP, "the tmpfs did not mount");
        return;
    }
    let urandom = alloc::format!("{}/urandom", mp);
    let random = alloc::format!("{}/random", mp);
    if crate::fs::vfs::vfs_mknod(&urandom, InodeMode::S_IFCHR | 0o666, 0x109).is_err()
        || crate::fs::vfs::vfs_mknod(&random, InodeMode::S_IFCHR | 0o666, 0x108).is_err()
    {
        test_skip(GROUP, "the nodes were not made");
        return;
    }
    let (Ok(fd_urandom), Ok(fd_random)) = (
        crate::fs::file_open(&urandom, 0o2, 0),
        crate::fs::file_open(&random, 0o2, 0),
    ) else {
        test_skip(GROUP, "the nodes did not open");
        return;
    };
    let expect = |name: &str, got: i64, want: i64| {
        if got == want {
            test_pass(name);
        } else {
            test_fail(name, &alloc::format!("answered {}", -got));
        }
    };

    // 1. The nodes answer RNDGETENTCNT; a pointer that is not there is
    //    EFAULT (the dispatch reached the node: another file would say
    //    ENOTTY), and so on both nodes.
    for (fd, what) in [(fd_urandom, "urandom"), (fd_random, "random")] {
        expect(
            &alloc::format!("RNDGETENTCNT on {what} with an unmapped pointer is EFAULT"),
            sys_ioctl([fd as u64, RNDGETENTCNT, UNMAPPED, 0, 0, 0]),
            -(EFAULT as i64),
        );
    }

    // 2. A request the nodes do not know is EINVAL.
    expect(
        "an unknown request on a random node is EINVAL",
        sys_ioctl([fd_urandom as u64, 0x1234, 0, 0, 0, 0]),
        -(EINVAL as i64),
    );

    // 3. The requests that change something ask for CAP_SYS_ADMIN
    //    before they read their argument.
    let cur: *mut crate::process::task::Task = match sched::current() {
        Some(t) => t,
        None => {
            test_skip(GROUP, "no current task in test context");
            return;
        }
    };
    if capable(CAP_SYS_ADMIN) {
        // SAFETY: cur is a live task pointer; cred_mut is exclusive here.
        let saved = unsafe { (*cur).cred_mut().clone() };
        // SAFETY: as above; the set is restored before the group ends.
        unsafe {
            let cred = (*cur).cred_mut();
            cred.cap_effective = cred.cap_effective.intersect(Cap::new(!(1u64 << CAP_SYS_ADMIN)));
        }
        for (request, what) in [
            (RNDCLEARPOOL, "RNDCLEARPOOL"),
            (RNDZAPENTCNT, "RNDZAPENTCNT"),
            (RNDRESEEDCRNG, "RNDRESEEDCRNG"),
            (RNDADDTOENTCNT, "RNDADDTOENTCNT"),
            (RNDADDENTROPY, "RNDADDENTROPY"),
        ] {
            expect(
                &alloc::format!("{what} is EPERM without CAP_SYS_ADMIN"),
                sys_ioctl([fd_urandom as u64, request, UNMAPPED, 0, 0, 0]),
                -(EPERM as i64),
            );
        }
        // SAFETY: as above.
        unsafe { *(*cur).cred_mut() = saved };
        if !capable(CAP_SYS_ADMIN) {
            test_skip(GROUP, "CAP_SYS_ADMIN was not restored");
            return;
        }
    } else {
        test_skip(GROUP, "the rows without CAP_SYS_ADMIN");
    }

    // 4. With the capability: the three that have no effect answer 0,
    //    and the two that read their argument say EFAULT of a pointer
    //    that is not there.
    for (request, what) in [
        (RNDCLEARPOOL, "RNDCLEARPOOL"),
        (RNDZAPENTCNT, "RNDZAPENTCNT"),
        (RNDRESEEDCRNG, "RNDRESEEDCRNG"),
    ] {
        expect(
            &alloc::format!("{what} is 0 with CAP_SYS_ADMIN"),
            sys_ioctl([fd_urandom as u64, request, UNMAPPED, 0, 0, 0]),
            0,
        );
    }
    for (request, what) in [
        (RNDADDTOENTCNT, "RNDADDTOENTCNT"),
        (RNDADDENTROPY, "RNDADDENTROPY"),
    ] {
        expect(
            &alloc::format!("{what} with an unmapped pointer is EFAULT"),
            sys_ioctl([fd_urandom as u64, request, UNMAPPED, 0, 0, 0]),
            -(EFAULT as i64),
        );
    }

    // 5. The two numbers a caller compares are one number.
    let shown = generate_entropy_avail();
    if shown == alloc::format!("{RANDOM_ENTROPY_BITS}\n").as_bytes() {
        test_pass("entropy_avail shows the bits RNDGETENTCNT hands out");
    } else {
        test_fail(
            "entropy_avail shows the bits RNDGETENTCNT hands out",
            &alloc::format!("{:?}", alloc::string::String::from_utf8_lossy(&shown)),
        );
    }

    // 6. Another file is left to the other handlers.
    if let Ok(fd_dir) = crate::fs::vfs::file_opendir(mp, 0) {
        let other = crate::fs::file::get_file_fd_safe(fd_dir)
            .and_then(|file| rand_file_ioctl(&file, RNDCLEARPOOL as u32, 0));
        if other.is_none() {
            test_pass("a directory is not a random node");
        } else {
            test_fail("a directory is not a random node", &alloc::format!("{other:?}"));
        }
        let _ = crate::fs::close_file_fd(fd_dir);
    } else {
        test_skip("a directory is not a random node", "the tmpfs did not open");
    }

    let _ = crate::fs::close_file_fd(fd_urandom);
    let _ = crate::fs::close_file_fd(fd_random);
}
