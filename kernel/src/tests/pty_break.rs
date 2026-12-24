//! Boot-time unit test of the requests that send a break to a pty.
//!
//! tcsendbreak() asks with TCSBRKP and tcdrain() with TCSBRK. The
//! reference's tty_ioctl hands both to send_break, which answers 0 when
//! the driver has no break_ctl, as a pty has not (LTP ptem01 sends a
//! break to the master and to the slave and wants 0 from both). Neither
//! request was known here.

use alloc::sync::Arc;
use crate::fs::pty::{PtyPair, PTMX_OPS, PTY_SLAVE_OPS, TCSBRK, TCSBRKP};
use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::fs::file::{File, FileFlags};

const GROUP: &str = "pty-break";

/// An open description of one end of the pair, never blocking.
fn end(pair: &Arc<PtyPair>, ops: &'static crate::fs::file::FileOps) -> File {
    let file = File::new(FileFlags::new(FileFlags::O_NONBLOCK));
    file.set_ops(ops);
    file.set_private_data(Arc::into_raw(pair.clone()) as *mut u8);
    file
}

pub fn test_pty_break() {
    test_group_start(GROUP);

    let root = match crate::fs::tmpfs::create_devpts_instance(None) {
        Ok(root) => root,
        Err(_) => {
            test_skip(GROUP, "no devpts instance");
            return;
        }
    };
    let dentry = Arc::new(crate::fs::dentry::Dentry::new("/".into()));
    dentry.set_inode(root.clone());
    let Some(pair) = crate::fs::pty::alloc_pty_of(&dentry, &root) else {
        test_skip(GROUP, "no pair");
        return;
    };
    let master = end(&pair, &PTMX_OPS);
    let slave = end(&pair, &PTY_SLAVE_OPS);

    for (end, what) in [(&master, "the master"), (&slave, "the slave")] {
        for (request, arg, how) in [
            (TCSBRKP, 10usize, "TCSBRKP with a duration of 10"),
            (TCSBRKP, 0, "TCSBRKP with no duration"),
            (TCSBRK, 10, "TCSBRK with a duration of 10"),
            (TCSBRK, 0, "TCSBRK with no duration"),
        ] {
            let name = alloc::format!("{how} on {what} answers 0");
            match crate::fs::pty::pty_ioctl(end, request, arg) {
                Some(0) => test_pass(&name),
                Some(r) => test_fail(&name, &alloc::format!("answered {r}")),
                None => test_fail(&name, "not answered"),
            }
        }
    }

    // Nothing reached the other side of either: both ends are opened
    // without blocking, so an empty side answers EAGAIN.
    let mut buf = [0u8; 64];
    let n = (PTMX_OPS.read.unwrap())(&master, &mut buf);
    if n <= 0 {
        test_pass("the master read nothing of the breaks");
    } else {
        test_fail("the master read nothing of the breaks", &alloc::format!("{n} bytes"));
    }
    let mut n = 0isize;
    for _ in 0..8 {
        let got = (PTY_SLAVE_OPS.read.unwrap())(&slave, &mut buf);
        if got <= 0 {
            break;
        }
        n += got;
    }
    if n == 0 {
        test_pass("the slave read nothing of the breaks");
    } else {
        test_fail("the slave read nothing of the breaks", &alloc::format!("{n} bytes"));
    }
}
