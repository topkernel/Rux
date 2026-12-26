//! Boot-time unit tests of the image in pieces that exec reads
//! (fs/file_image.rs).
//!
//! The whole-file reader needed one allocation of the file's size. With
//! the kernel heap fragmented (the first run of the 72-hour soak,
//! 2026-12-27: 583 MB free, largest block 256 KB) no exec of a file above
//! the largest block succeeded. The rows here are the ones a boot task
//! reaches: the byte accessors across the ends of pieces, the header
//! lookups with a header table that straddles two pieces, and a file
//! larger than one piece read through the real reader.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::fs::elf::{Elf64Phdr, ElfPtType};
use crate::fs::file::get_file_fd;
use crate::fs::file_image::{FileImage, PIECE};
use crate::fs::file_close;
use crate::fs::memfd::{self, MFD_ALLOW_SEALING};

const GROUP: &str = "file-image";

/// `n` bytes that differ from their neighbours.
fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i.wrapping_mul(7).wrapping_add(3)) as u8).collect()
}

fn image_of(data: &[u8]) -> FileImage {
    let pieces: Vec<Box<[u8]>> = data.chunks(PIECE).map(|c| Box::from(c)).collect();
    FileImage::from_pieces(pieces)
}

fn same(image: &FileImage, off: usize, n: usize) -> bool {
    let mut buf = alloc::vec![0u8; n];
    let got = image.read_at(off, &mut buf);
    got == n && buf.as_slice() == &bytes(off + n)[off..]
}

fn put_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

fn put_phdr(b: &mut [u8], off: usize, p_type: u32, p_offset: u64, p_filesz: u64) {
    put_u32(b, off, p_type);
    put_u32(b, off + 4, 5);
    put_u64(b, off + 8, p_offset);
    put_u64(b, off + 16, 0x400000);
    put_u64(b, off + 24, 0x400000);
    put_u64(b, off + 32, p_filesz);
    put_u64(b, off + 40, p_filesz);
    put_u64(b, off + 48, 0x1000);
}

/// An ELF image of `len` bytes whose header table starts 28 bytes before
/// the end of the first piece: every header lies half in one piece, half
/// in the next. The first header is PT_INTERP for `/lib/ld.so`.
fn elf_image(len: usize, phnum: u16) -> FileImage {
    let mut b = bytes(len);
    b[..16].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    put_u16(&mut b, 16, 2);
    put_u16(&mut b, 18, 62);
    put_u32(&mut b, 20, 1);
    put_u64(&mut b, 24, 0x401000);
    put_u64(&mut b, 32, (PIECE - 28) as u64);
    put_u64(&mut b, 40, 0);
    put_u32(&mut b, 48, 0);
    put_u16(&mut b, 52, 64);
    put_u16(&mut b, 54, 56);
    put_u16(&mut b, 56, phnum);
    put_u16(&mut b, 58, 64);
    put_phdr(&mut b, PIECE - 28, ElfPtType::PT_INTERP as u32, (PIECE + 100) as u64, 11);
    put_phdr(&mut b, PIECE + 28, ElfPtType::PT_LOAD as u32, 0, 4096);
    b[PIECE + 100..PIECE + 111].copy_from_slice(b"/lib/ld.so\0");
    image_of(&b)
}

pub fn test_file_image() {
    test_group_start(GROUP);

    let n = 2 * PIECE + 5000;
    let image = image_of(&bytes(n));
    let name = "the bytes come out across the ends of pieces";
    if image.len() == n
        && same(&image, 0, PIECE)
        && same(&image, PIECE - 100, 200)
        && same(&image, 2 * PIECE - 1, 4096)
        && same(&image, n - 4096, 4096)
    {
        test_pass(name);
    } else {
        test_fail(name, "a range that crosses a piece end reads wrong");
    }

    let name = "a read past the end is short, a read beyond it empty";
    let mut buf = [0u8; 64];
    if image.read_at(n - 10, &mut buf) == 10 && buf[..10] == bytes(n)[n - 10..]
        && image.read_at(n, &mut buf) == 0
        && image.read_at(usize::MAX - 3, &mut buf) == 0
    {
        test_pass(name);
    } else {
        test_fail(name, "the end of the image is not honoured");
    }

    let name = "a range is inside the image or it is not";
    if image.contains(0, n) && image.contains(n - 1, 1) && !image.contains(1, n)
        && !image.contains(n, 1) && !image.contains(usize::MAX, 1)
    {
        test_pass(name);
    } else {
        test_fail(name, "the bounds answer is wrong");
    }

    let name = "a header table that straddles two pieces is read whole";
    let elf = elf_image(PIECE + 4096, 2);
    let ehdr = elf.ehdr();
    let ph0 = ehdr.as_ref().and_then(|e| elf.phdr_at(e, 0));
    let ph1 = ehdr.as_ref().and_then(|e| elf.phdr_at(e, 1));
    let ph2 = ehdr.as_ref().and_then(|e| elf.phdr_at(e, 2));
    let ok = |ph: &Option<Elf64Phdr>, t: ElfPtType, off: u64, sz: u64| {
        ph.as_ref().map_or(false, |p| {
            p.p_type == t as u32 && p.p_offset == off && p.p_filesz == sz
                && p.p_flags == 5 && p.p_vaddr == 0x400000 && p.p_memsz == sz
        })
    };
    let path = ehdr.as_ref().and_then(|e| elf.interpreter_path(e));
    if let Some(e) = ehdr.as_ref() {
        if e.e_entry == 0x401000 && e.e_phnum == 2 && e.e_phoff as usize == PIECE - 28
            && elf.phdr_count(e) == Some(2)
            && ok(&ph0, ElfPtType::PT_INTERP, (PIECE + 100) as u64, 11)
            && ok(&ph1, ElfPtType::PT_LOAD, 0, 4096)
            && ph2.is_none()
            && path.as_deref() == Some("/lib/ld.so")
        {
            test_pass(name);
        } else {
            test_fail(name, "a header or the interpreter path reads wrong");
        }
    } else {
        test_fail(name, "the ELF header was not read");
    }

    let name = "a header table that runs past the image gives no count";
    let elf = elf_image(PIECE + 4096, 2000);
    if let Some(e) = elf.ehdr() {
        if elf.phdr_count(&e).is_none() && elf.interpreter_path(&e).is_none()
            && elf.phdr_at(&e, 0).is_some() && elf.phdr_at(&e, 2000).is_none()
        {
            test_pass(name);
        } else {
            test_fail(name, "a count was given for a table outside the image");
        }
    } else {
        test_fail(name, "the ELF header was not read");
    }

    let name = "bytes that are not an ELF header give none";
    if image_of(&bytes(4096)).ehdr().is_none() && image_of(&bytes(40)).ehdr().is_none() {
        test_pass(name);
    } else {
        test_fail(name, "a header was read out of other bytes");
    }

    // The LTP test execve03 execs a file of no bytes and wants ENOEXEC:
    // the reader that hands out an empty buffer answered (the file is
    // empty); that is an empty image, whose header check fails, not a
    // missing one (which read as ENOENT) nor a failed allocation (which
    // read as ENOMEM, LTP 2026-12-27).
    let name = "an empty buffer is an empty image, not a missing one";
    match FileImage::from_vec(&[]) {
        Some(empty) if empty.is_empty() && empty.ehdr().is_none() => test_pass(name),
        Some(_) => test_fail(name, "an image came out with bytes"),
        None => test_fail(name, "the empty buffer read as a missing image"),
    }

    let name = "a file larger than one piece is read whole through the reader";
    let Ok(fd) = memfd::memfd_create(b"image-test", MFD_ALLOW_SEALING) else {
        test_skip(name, "the memfd was not made");
        return;
    };
    let Some(file) = get_file_fd(fd) else {
        let _ = file_close(fd);
        test_skip(name, "the descriptor was not found");
        return;
    };
    let data = bytes(3 * PIECE + 12345);
    let written = file.write_slice(&data);
    let sought = file.lseek(0, 0);
    let read = FileImage::read_from(&file);
    match read {
        Ok(Some(img)) => {
            if written as usize == data.len() && sought == 0 && img.len() == data.len()
                && same(&img, 0, PIECE) && same(&img, 3 * PIECE - 7, 9000)
                && same(&img, data.len() - 12345, 12345)
                && img.read_at(img.len(), &mut [0u8; 1]) == 0
            {
                test_pass(name);
            } else {
                test_fail(name, "the file came back other than it was written");
            }
        }
        Ok(None) => test_fail(name, "the file read as empty"),
        Err(_) => test_fail(name, "the reader failed"),
    }
    let _ = file_close(fd);

    let name = "an empty file reads as no image";
    let Ok(fd) = memfd::memfd_create(b"image-empty", 0) else {
        test_skip(name, "the memfd was not made");
        return;
    };
    if let Some(file) = get_file_fd(fd) {
        if let Ok(None) = FileImage::read_from(&file) {
            test_pass(name);
        } else {
            test_fail(name, "an image came out of an empty file");
        }
    } else {
        test_skip(name, "the descriptor was not found");
    }
    let _ = file_close(fd);
}
