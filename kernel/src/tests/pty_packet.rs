//! Packet mode of a pty master (TIOCPKT) and the flow control it reports.
//!
//! A terminal emulator puts the master in packet mode and reads a status
//! byte ahead of the data: TIOCPKT_DATA before output, and a packet of
//! its own for a change on the slave — its output stopped or started by
//! ^S and ^Q, its queues flushed, its termios changed. The emulator of
//! GNOME sets packet mode right after posix_openpt and gives the
//! terminal up when the request fails ("Failed to open PTY:
//! Inappropriate ioctl for device", 2026-12-09): until then this kernel
//! answered ENOTTY and no graphical terminal could start a shell.
//!
//! The tests write through both ends of one pair and read what each end
//! answers.

use alloc::format;
use alloc::sync::Arc;
use crate::fs::dentry::DArc;
use alloc::vec::Vec;
use crate::fs::event_notify::poll_events::{POLLIN, POLLOUT, POLLWRNORM, POLLRDNORM};
use crate::fs::file::{File, FileFlags};
use crate::fs::dentry::Dentry;
use crate::fs::pty::{
    PtyPair, PTMX_OPS, PTY_SLAVE_OPS, TIOCPKT_DATA, TIOCPKT_DOSTOP, TIOCPKT_FLUSHWRITE,
    TIOCPKT_IOCTL, TIOCPKT_NOSTOP, TIOCPKT_START, TIOCPKT_STOP,
};
use crate::fs::tty::{ECHO, ICANON, IXON};
use super::{test_fail, test_group_start, test_pass};

const IXANY: u32 = 0o4000;
const EXTPROC: u32 = 0x0001_0000;
const EAGAIN: isize = -(crate::errno::constants::EAGAIN as isize);

/// A pair in an instance of the test's own: the open of a master makes
/// one the same way (pty_open_of below).
fn new_pair() -> Option<Arc<PtyPair>> {
    let root = crate::fs::tmpfs::create_devpts_instance(None).ok()?;
    let dentry = DArc::new(Dentry::new("/".into()));
    dentry.set_inode(root.clone());
    crate::fs::pty::alloc_pty_of(&dentry, &root)
}

/// An open description of one end of the pair, never blocking.
fn end(pair: &Arc<PtyPair>, ops: &'static crate::fs::file::FileOps) -> File {
    let file = File::new(FileFlags::new(FileFlags::O_NONBLOCK));
    file.set_ops(ops);
    file.set_private_data(Arc::into_raw(pair.clone()) as *mut u8);
    file
}

/// A read of the master into `out`; what it read, or nothing on an error.
fn master_read_into(file: &File, out: &mut Vec<u8>) -> isize {
    let mut buf = [0u8; 64];
    let n = (PTMX_OPS.read.unwrap())(file, &mut buf);
    if n > 0 {
        out.clear();
        out.extend_from_slice(&buf[..n as usize]);
    }
    n
}

fn master_write(file: &File, bytes: &[u8]) -> isize {
    (PTMX_OPS.write.unwrap())(file, bytes)
}

fn slave_write(file: &File, bytes: &[u8]) -> isize {
    (PTY_SLAVE_OPS.write.unwrap())(file, bytes)
}

fn slave_read(file: &File) -> Vec<u8> {
    let mut buf = [0u8; 64];
    let n = (PTY_SLAVE_OPS.read.unwrap())(file, &mut buf);
    if n > 0 {
        buf[..n as usize].to_vec()
    } else {
        Vec::new()
    }
}

/// What the master reads next: its bytes, or nothing when the read fails.
fn master_gets(file: &File) -> Vec<u8> {
    let mut got = Vec::new();
    master_read_into(file, &mut got);
    got
}

/// Whether the master's next read answers `errno`.
fn master_read_fails_with(file: &File, errno: isize) -> bool {
    let mut got = Vec::new();
    master_read_into(file, &mut got) == errno
}

fn check(name: &str, got: Vec<u8>, expected: &[u8]) {
    if got == expected {
        test_pass(name);
    } else {
        test_fail(name, &format!("got {:?}, expected {:?}", got, expected));
    }
}

fn check_is(name: &str, holds: bool) {
    if holds {
        test_pass(name);
    } else {
        test_fail(name, "assertion failed");
    }
}

/// Change the slave's termios the way TCSETS does.
fn set_termios(pair: &PtyPair, edit: impl FnOnce(&mut crate::fs::tty::Termios)) {
    let old = pair.tty.get_termios();
    let mut new = old;
    edit(&mut new);
    pair.tty.set_termios(new);
    pair.termios_changed(&old);
}

pub fn test_pty_packet_mode() {
    test_group_start("pty packet mode");
    let Some(pair) = new_pair() else {
        test_fail("pty packet mode", "no pair");
        return;
    };
    // Raw on the slave: what the master writes is there to read at once.
    set_termios(&pair, |tio| tio.c_lflag &= !(ICANON | ECHO));
    let master = end(&pair, &PTMX_OPS);
    let slave = end(&pair, &PTY_SLAVE_OPS);

    // 1. Without packet mode the output is read as it is; the stop and
    // start characters act with IXON on, and are not input.
    check_is("the slave writes its output", slave_write(&slave, b"ab") == 2);
    check("without packet mode the master reads the output as it is", master_gets(&master), b"ab");
    check_is("a stop character is taken by the master", master_write(&master, &[0x13]) == 1);
    check_is("a stopped slave writes nothing", slave_write(&slave, b"cd") == 0);
    check_is("a start character is taken by the master", master_write(&master, &[0x11]) == 1);
    check_is("the started slave writes again", slave_write(&slave, b"cd") == 2);
    check("and the master reads that output", master_gets(&master), b"cd");
    master_write(&master, &[0x13, b'x']);
    check("a stop character is not input", slave_read(&slave), b"x");
    master_write(&master, &[0x11]);
    // Without IXON the stop character is input like any other.
    set_termios(&pair, |tio| tio.c_iflag &= !IXON);
    master_write(&master, &[0x13, b'y']);
    check("without IXON the stop character is input", slave_read(&slave), &[0x13, b'y']);
    set_termios(&pair, |tio| tio.c_iflag |= IXON);

    // 2. Packet mode.
    pair.packet.store(true, core::sync::atomic::Ordering::Release);
    check_is("the slave writes its output in packet mode", slave_write(&slave, b"hi") == 2);
    check(
        "in packet mode the output follows its status byte",
        master_gets(&master),
        &[TIOCPKT_DATA, b'h', b'i'],
    );
    check_is("a stop character is taken by the master", master_write(&master, &[0x13]) == 1);
    check("a stop is read as a packet of its own", master_gets(&master), &[TIOCPKT_STOP]);
    check_is("a stopped slave writes nothing", slave_write(&slave, b"no") == 0);
    master_write(&master, &[0x13]);
    check_is("a stop that changes nothing reports nothing", master_read_fails_with(&master, EAGAIN));
    master_write(&master, &[0x11]);
    check("a start is read as a packet of its own", master_gets(&master), &[TIOCPKT_START]);
    check_is("the started slave writes again", slave_write(&slave, b"ok") == 2);
    check("and the master reads that output", master_gets(&master), &[TIOCPKT_DATA, b'o', b'k']);

    // 3. A change of state is read before the data that waits.
    pair.report_status(TIOCPKT_FLUSHWRITE);
    check_is("data waits behind it", slave_write(&slave, b"z") == 1);
    check("a change of state is read before the data", master_gets(&master), &[TIOCPKT_FLUSHWRITE]);
    check("then the data", master_gets(&master), &[TIOCPKT_DATA, b'z']);

    // 4. The termios of the slave (pty_set_termios).
    set_termios(&pair, |tio| tio.c_iflag &= !IXON);
    check("flow control switched off is reported", master_gets(&master), &[TIOCPKT_NOSTOP]);
    set_termios(&pair, |tio| tio.c_iflag |= IXON);
    check("flow control switched on is reported", master_gets(&master), &[TIOCPKT_DOSTOP]);
    set_termios(&pair, |tio| tio.c_lflag |= EXTPROC);
    check("EXTPROC set is reported", master_gets(&master), &[TIOCPKT_IOCTL]);
    set_termios(&pair, |tio| tio.c_lflag &= !EXTPROC);
    check("EXTPROC cleared is reported", master_gets(&master), &[TIOCPKT_IOCTL]);

    // 5. Stopped through TCXONC: IXANY does not start it; stopped by a
    // character, IXANY does.
    pair.set_slave_output(true, true);
    check("a stop through TCXONC is reported", master_gets(&master), &[TIOCPKT_STOP]);
    set_termios(&pair, |tio| tio.c_iflag |= IXANY);
    check_is("IXANY alone is not reported", master_read_fails_with(&master, EAGAIN));
    master_write(&master, b"k");
    check_is("a stop through TCXONC is not undone by a character", slave_write(&slave, b"no") == 0);
    pair.set_slave_output(false, true);
    check("a start through TCXONC is reported", master_gets(&master), &[TIOCPKT_START]);
    master_write(&master, &[0x13]);
    check_is("a character reaches the slave after the stop", slave_read(&slave) == b"k");
    check("a stop character is reported", master_gets(&master), &[TIOCPKT_STOP]);
    master_write(&master, b"m");
    check("with IXANY a character starts the output", master_gets(&master), &[TIOCPKT_START]);
    check_is("and reaches the slave", slave_read(&slave) == b"m");
    check_is("the output runs", slave_write(&slave, b"on") == 2);
    check("the master reads it", master_gets(&master), &[TIOCPKT_DATA, b'o', b'n']);

    // 6. What a poll answers, and the flush of the master's reads.
    let poll = PTMX_OPS.poll.unwrap();
    check_is(
        "with nothing to read the master is writable",
        poll(&master, POLLIN | POLLOUT) == (POLLOUT | POLLWRNORM),
    );
    pair.report_status(TIOCPKT_FLUSHWRITE);
    check_is(
        "a waiting status makes the master readable",
        poll(&master, POLLIN | POLLOUT) == (POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM),
    );
    check_is("the status is read", master_gets(&master) == [TIOCPKT_FLUSHWRITE]);
    pair.master_stopped.store(true, core::sync::atomic::Ordering::Release);
    check_is("a stopped master is not writable", poll(&master, POLLIN | POLLOUT) == 0);
    check_is("a stopped master writes nothing", master_write(&master, b"a") == 0);
    pair.master_stopped.store(false, core::sync::atomic::Ordering::Release);
    slave_write(&slave, b"q");
    pair.master_rx_flush();
    check_is("a flushed master has nothing to read", master_read_fails_with(&master, EAGAIN));

    // 7. The output a closed slave leaves behind is read first; after it
    // the read reports the slave gone (EIO). A command that writes and
    // exits loses nothing that way.
    let Some(pair) = new_pair() else {
        return test_fail("the output of a closed slave", "no pair");
    };
    let master = end(&pair, &PTMX_OPS);
    let slave = File::new(FileFlags::new(FileFlags::O_NONBLOCK));
    slave.set_ops(&PTY_SLAVE_OPS);
    pair.set_lock(false);
    check_is("the slave opens", crate::fs::pty::slave_open(&slave, pair.index) == 0);
    check_is("the slave writes", slave_write(&slave, b"last words") == 10);
    (PTY_SLAVE_OPS.close.unwrap())(&slave);
    check("the output the slave left is read first", master_gets(&master), b"last words");
    check_is("then the read reports the slave gone", master_read_fails_with(&master, -5));
}
