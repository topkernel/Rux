//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! A memfd is an unlinked file of the kernel's internal tmpfs instance,
//! and its seals are the shmem seals (tests/memfd_shmem.rs).
//!
//! Until 2026-12-08 a memfd kept its content in a private buffer and
//! every shared mapping of it was a private copy. libffi maps its closure
//! memory twice from one memfd and checks that both show the same bytes;
//! the check failed and it called abort(), so the greeter's gnome-shell
//! of Ubuntu 24.04 died before its session registered.
//!
//! The checks here are the reference's (mm/memfd.c, mm/shmem.c): what
//! each seal stops, and what it leaves alone. The shared mappings
//! themselves need user address space; a guest probe holds those.
//! Runs on the boot task, which has a descriptor table.

use alloc::format;
use alloc::sync::Arc;

use super::test_group_start;
use crate::fs::file::{File, FileFlags};
use crate::fs::inode::InodeMode;
use crate::fs::memfd::{self, MFD_ALLOW_SEALING, MFD_CLOEXEC, MFD_EXEC, MFD_NOEXEC_SEAL};
use crate::fs::tmpfs::{
    self, F_ALL_SEALS, F_SEAL_EXEC, F_SEAL_FUTURE_WRITE, F_SEAL_GROW, F_SEAL_SEAL, F_SEAL_SHRINK,
    F_SEAL_WRITE,
};
use crate::fs::vfs::{
    fcntl, file_fcntl, file_open, file_write, vfs_fallocate, vfs_ftruncate,
};

const EPERM: i32 = -1;
const EINVAL: i32 = -22;
const EBUSY: i32 = -16;
const REG: u32 = InodeMode::S_IFREG;

/// A memfd and the file behind its descriptor.
struct Memfd {
    fd: usize,
    file: Arc<File>,
}

impl Memfd {
    /// A memfd made with `flags`; None when the call fails (reported).
    fn new(flags: u32) -> Option<Self> {
        let fd = match memfd::memfd_create(b"shmem-test", flags) {
            Ok(fd) => fd,
            Err(e) => {
                crate::tests::test_fail(
                    "memfd_create gives a descriptor",
                    &alloc::format!("flags {:#x}: errno {}", flags, -e),
                );
                return None;
            }
        };
        let file = crate::fs::get_file_fd(fd)?;
        Some(Memfd { fd, file })
    }

    fn seals(&self) -> Result<usize, i32> {
        file_fcntl(self.fd, fcntl::F_GET_SEALS, 0)
    }

    fn add_seals(&self, seals: u32) -> Result<usize, i32> {
        file_fcntl(self.fd, fcntl::F_ADD_SEALS, seals as usize)
    }

    fn write(&self, data: &[u8]) -> Result<usize, i32> {
        file_write(self.fd, data, data.len())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> isize {
        self.file.read_at_slice(offset, buf)
    }

    fn truncate(&self, size: i64) -> Result<(), i32> {
        vfs_ftruncate(self.fd, size)
    }

    fn size(&self) -> u64 {
        self.file.get_inode().map_or(0, |inode| inode.get_size())
    }

    fn mode(&self) -> u32 {
        node(self).map_or(0, |n| *n.mode.lock())
    }

    /// Seek to `pos` so the next write lands there.
    fn seek(&self, pos: isize) {
        self.file.lseek(pos, 0);
    }
}

/// The node behind a memfd descriptor.
fn node(memfd: &Memfd) -> Option<&tmpfs::TmpfsNode> {
    tmpfs::shmem_file_node(&memfd.file)
}

pub fn test_memfd_shmem() {
    test_group_start("memfd: an unlinked file of the internal tmpfs instance, with shmem seals");

    // --- what the descriptor is, and what a fresh one holds ---
    let Some(plain) = Memfd::new(MFD_CLOEXEC) else { return };
    crate::test_assert!(
        tmpfs::is_tmpfs_file(&plain.file),
        "a memfd file is a tmpfs file: it has the tmpfs file operations"
    );
    crate::test_assert!(
        tmpfs::is_shmem_file(&plain.file),
        "a memfd file belongs to the internal tmpfs instance"
    );
    crate::test_assert_eq!(plain.mode(), REG | 0o777, "a fresh memfd is a regular file with mode 0777");
    crate::test_assert_eq!(plain.size(), 0, "a fresh memfd is empty");
    crate::test_assert_eq!(plain.seals(), Ok(F_SEAL_SEAL as usize), "without MFD_ALLOW_SEALING the seal set is F_SEAL_SEAL");
    crate::test_assert_eq!(plain.add_seals(F_SEAL_GROW), Err(EPERM), "without MFD_ALLOW_SEALING no seal can be added");
    let _ = crate::fs::close_file_fd(plain.fd);

    let Some(m) = Memfd::new(MFD_CLOEXEC | MFD_ALLOW_SEALING) else { return };
    crate::test_assert_eq!(m.seals(), Ok(0), "with MFD_ALLOW_SEALING the seal set starts empty");
    crate::test_assert_eq!(m.add_seals(!F_ALL_SEALS & 0xffff), Err(EINVAL), "a seal bit the ABI does not define is EINVAL");

    // --- the content is tmpfs content ---
    crate::test_assert_eq!(m.write(b"abc"), Ok(3), "a write stores its bytes");
    crate::test_assert_eq!(m.size(), 3, "the size follows the write");
    crate::test_assert_eq!(m.truncate(8192), Ok(()), "the file grows by ftruncate");
    let mut buf = [0xffu8; 16];
    crate::test_assert_eq!(m.read_at(4096, &mut buf), 16, "a page inside the size reads in full");
    crate::test_assert!(
        buf.iter().all(|&b| b == 0),
        "a page never written reads as zero"
    );
    crate::test_assert_eq!(m.read_at(0, &mut buf), 16, "the first page reads in full");
    crate::test_assert!(&buf[..3] == b"abc", "what a write stored is what a read returns");

    // --- F_SEAL_SHRINK and F_SEAL_GROW ---
    crate::test_assert_eq!(m.add_seals(F_SEAL_SHRINK), Ok(0), "F_SEAL_SHRINK is added");
    crate::test_assert_eq!(m.truncate(4096), Err(EPERM), "under F_SEAL_SHRINK the file does not shrink");
    crate::test_assert_eq!(m.truncate(12288), Ok(()), "under F_SEAL_SHRINK the file still grows");
    crate::test_assert_eq!(m.add_seals(F_SEAL_GROW), Ok(0), "F_SEAL_GROW is added");
    crate::test_assert_eq!(m.truncate(16384), Err(EPERM), "under F_SEAL_GROW the file does not grow");
    m.seek(12288);
    crate::test_assert_eq!(m.write(b"x"), Err(EPERM), "under F_SEAL_GROW a write cannot end past the size");
    m.seek(0);
    crate::test_assert_eq!(m.write(b"x"), Ok(1), "under F_SEAL_GROW a write inside the file is stored");
    crate::test_assert_eq!(m.seals(), Ok((F_SEAL_SHRINK | F_SEAL_GROW) as usize), "seals accumulate");
    crate::test_assert_eq!(vfs_fallocate(m.fd, 0, 0, 4096), Ok(()), "under F_SEAL_GROW fallocate inside the size works");
    crate::test_assert_eq!(vfs_fallocate(m.fd, 0, 12288, 8192), Err(EPERM), "under F_SEAL_GROW fallocate cannot end past the size");
    let _ = crate::fs::close_file_fd(m.fd);

    // --- F_SEAL_WRITE ---
    let Some(m) = Memfd::new(MFD_CLOEXEC | MFD_ALLOW_SEALING) else { return };
    crate::test_assert_eq!(m.write(b"hello"), Ok(5), "the file has five bytes");
    crate::test_assert_eq!(m.add_seals(F_SEAL_WRITE), Ok(0), "F_SEAL_WRITE is added");
    crate::test_assert_eq!(m.write(b"!"), Err(EPERM), "under F_SEAL_WRITE nothing is written");
    crate::test_assert_eq!(m.truncate(8192), Ok(()), "F_SEAL_WRITE alone leaves the size alone");
    crate::test_assert_eq!(vfs_fallocate(m.fd, 0, 0, 16384), Ok(()), "under F_SEAL_WRITE a plain fallocate still allocates");
    crate::test_assert_eq!(m.size(), 16384, "and the file grew to 16384");
    crate::test_assert_eq!(vfs_fallocate(m.fd, 0x03, 0, 4096), Err(EPERM), "under F_SEAL_WRITE a punch hole is EPERM");
    crate::test_assert_eq!(node(&m).map(|n| n.seal_check_mmap(false)), Some(Err(EPERM)), "under F_SEAL_WRITE no shared mapping can be made, read-only ones included");
    crate::test_assert_eq!(m.add_seals(F_SEAL_SHRINK), Ok(0), "a file that is already F_SEAL_WRITE can take one more seal");
    let _ = crate::fs::close_file_fd(m.fd);

    // --- F_SEAL_FUTURE_WRITE ---
    let Some(m) = Memfd::new(MFD_CLOEXEC | MFD_ALLOW_SEALING) else { return };
    crate::test_assert_eq!(m.add_seals(F_SEAL_FUTURE_WRITE), Ok(0), "F_SEAL_FUTURE_WRITE is added");
    crate::test_assert_eq!(m.write(b"still"), Err(EPERM), "under F_SEAL_FUTURE_WRITE nothing is written either");
    crate::test_assert_eq!(node(&m).map(|n| n.seal_check_mmap(true)), Some(Err(EPERM)), "under F_SEAL_FUTURE_WRITE a writable shared mapping is refused");
    crate::test_assert_eq!(node(&m).map(|n| n.seal_check_mmap(false)), Some(Ok(())), "under F_SEAL_FUTURE_WRITE a read-only shared mapping is allowed");
    crate::test_assert_eq!(vfs_fallocate(m.fd, 0x03, 0, 4096), Err(EPERM), "under F_SEAL_FUTURE_WRITE a punch hole is EPERM");
    let _ = crate::fs::close_file_fd(m.fd);

    // --- adding F_SEAL_WRITE while the file is mapped ---
    let Some(m) = Memfd::new(MFD_CLOEXEC | MFD_ALLOW_SEALING) else { return };
    let mapped = node(&m);
    crate::test_assert_eq!(mapped.map(|n| n.seal_add(F_SEAL_WRITE, true)), Some(Err(EBUSY)), "F_SEAL_WRITE is EBUSY while a shared mapping exists");
    crate::test_assert_eq!(mapped.map(|n| n.seal_add(F_SEAL_WRITE, false)), Some(Ok(())), "F_SEAL_WRITE is added once no mapping exists");
    let _ = crate::fs::close_file_fd(m.fd);

    // --- MFD_NOEXEC_SEAL and F_SEAL_EXEC ---
    let Some(m) = Memfd::new(MFD_CLOEXEC | MFD_NOEXEC_SEAL) else { return };
    crate::test_assert_eq!(m.mode(), REG | 0o666, "MFD_NOEXEC_SEAL takes the execute bits off the file");
    crate::test_assert_eq!(m.seals(), Ok(F_SEAL_EXEC as usize), "MFD_NOEXEC_SEAL seals F_SEAL_EXEC");
    crate::test_assert_eq!(node(&m).map(|n| n.seal_check_mode(REG | 0o777)), Some(Err(EPERM)), "under F_SEAL_EXEC the execute bits cannot come back");
    crate::test_assert_eq!(node(&m).map(|n| n.seal_check_mode(REG | 0o600)), Some(Ok(())), "under F_SEAL_EXEC the other bits still change");
    crate::test_assert_eq!(m.add_seals(F_SEAL_SEAL), Ok(0), "a file with MFD_NOEXEC_SEAL takes more seals");
    crate::test_assert_eq!(m.add_seals(F_SEAL_SHRINK), Err(EPERM), "F_SEAL_SEAL stops every later seal");
    let _ = crate::fs::close_file_fd(m.fd);

    let Some(m) = Memfd::new(MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_EXEC) else { return };
    crate::test_assert_eq!(m.mode(), REG | 0o777, "MFD_EXEC leaves the file executable");
    crate::test_assert_eq!(m.add_seals(F_SEAL_EXEC), Ok(0), "F_SEAL_EXEC is added to an executable file");
    crate::test_assert_eq!(
        m.seals(),
        Ok((F_SEAL_EXEC | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) as usize),
        "F_SEAL_EXEC on an executable file brings the write and size seals with it"
    );
    crate::test_assert_eq!(m.write(b"x"), Err(EPERM), "the file that took F_SEAL_EXEC no longer writes");
    let _ = crate::fs::close_file_fd(m.fd);

    // --- a file that is not a memfd ---
    crate::test_assert_eq!(
        memfd::memfd_create(b"x", MFD_EXEC | MFD_NOEXEC_SEAL).err(),
        Some(EINVAL),
        "MFD_EXEC with MFD_NOEXEC_SEAL is EINVAL"
    );
    // A regular file of a mounted tmpfs is a shmem file too: its seal set
    // is F_SEAL_SEAL and it takes no seal.
    const SHM: &str = "/tmp/memfd-seals";
    const GET_ON_SHM: &str = "F_GET_SEALS on a file of a mounted tmpfs is F_SEAL_SEAL";
    const ADD_ON_SHM: &str = "F_ADD_SEALS on a file of a mounted tmpfs is EPERM";
    let made = crate::fs::mount::do_mount("none", SHM, "tmpfs", 0, None)
        .and_then(|_| file_open(&format!("{}/file", SHM)[..], FileFlags::O_RDWR | FileFlags::O_CREAT | FileFlags::O_EXCL, 0o600));
    match made {
        Ok(shm) => {
            crate::test_assert_eq!(file_fcntl(shm, fcntl::F_GET_SEALS, 0), Ok(F_SEAL_SEAL as usize), GET_ON_SHM);
            crate::test_assert_eq!(
                file_fcntl(shm, fcntl::F_ADD_SEALS, F_SEAL_WRITE as usize),
                Err(EPERM),
                ADD_ON_SHM
            );
            let _ = crate::fs::close_file_fd(shm);
        }
        Err(e) => {
            crate::tests::test_fail(GET_ON_SHM, &alloc::format!("errno {}", -e));
            crate::tests::test_fail(ADD_ON_SHM, &alloc::format!("errno {}", -e));
        }
    }

    if let Ok(null) = file_open("/dev/null", FileFlags::O_RDWR, 0) {
        crate::test_assert_eq!(
            file_fcntl(null, fcntl::F_GET_SEALS, 0),
            Err(EINVAL),
            "F_GET_SEALS on a file that is not a memfd is EINVAL"
        );
        crate::test_assert_eq!(
            file_fcntl(null, fcntl::F_ADD_SEALS, F_SEAL_WRITE as usize),
            Err(EINVAL),
            "F_ADD_SEALS on a file that is not a memfd is EINVAL"
        );
        let _ = crate::fs::close_file_fd(null);
    } else {
        crate::tests::test_fail("F_GET_SEALS on a file that is not a memfd is EINVAL", "/dev/null did not open");
        crate::tests::test_fail("F_ADD_SEALS on a file that is not a memfd is EINVAL", "/dev/null did not open");
    }
}
