//! A file image held in pieces: the program and the dynamic loader of an
//! exec.
//!
//! The exec path used to read the whole program file, and then its
//! interpreter, into one allocation of the file's size. The kernel heap
//! is a fixed region without compaction: under a day's load it ends up
//! with hundreds of megabytes free and no block larger than a few
//! hundred kilobytes (the first run of the 72-hour soak, 2026-12-27:
//! 583 MB free, largest block 256 KB), and every exec of a file above
//! that size failed, the task was killed by the allocation error path,
//! and with the shell's own tools above it no command ran any more. The
//! reference never needs the file contiguous: it reads the headers
//! through the file and maps the segments from the page cache.
//!
//! Here the image is a row of pieces of at most [`PIECE`] bytes, filled
//! in order from the file. The largest allocation is one piece however
//! large the file; a piece that cannot be allocated is an error the
//! caller reports (ENOMEM), not a killed task.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::mem::size_of;

use crate::errno::Errno;
use crate::fs::elf::{Elf64Ehdr, Elf64Phdr, ElfPtType};

/// One piece of an image: an order-3 block of the kernel heap.
pub const PIECE: usize = 32 * 1024;

pub struct FileImage {
    /// Piece `i` holds the bytes [i * PIECE, i * PIECE + pieces[i].len()):
    /// every piece but the last is full.
    pieces: Vec<Box<[u8]>>,
    len: usize,
}

impl FileImage {
    /// One piece, zero-filled; `None` when it cannot be allocated.
    fn new_piece() -> Option<Vec<u8>> {
        let mut piece = Vec::new();
        piece.try_reserve_exact(PIECE).ok()?;
        piece.resize(PIECE, 0);
        Some(piece)
    }

    fn push(&mut self, piece: Vec<u8>, filled: usize) {
        let mut piece = piece;
        piece.truncate(filled);
        self.len += filled;
        self.pieces.push(piece.into_boxed_slice());
    }

    /// Read `file` from its position to the end of the file. `Ok(None)`
    /// when the first read returned nothing (an empty file, or a read
    /// that failed at once: the reader's old answer for both).
    pub fn read_from(file: &crate::fs::file::File) -> Result<Option<Self>, i32> {
        let mut image = FileImage {
            pieces: Vec::new(),
            len: 0,
        };
        loop {
            let Some(mut piece) = Self::new_piece() else {
                return Err(-(Errno::OutOfMemory as i32));
            };
            let mut filled = 0usize;
            let mut at_end = false;
            while filled < PIECE {
                let n = file.read_slice(&mut piece[filled..]);
                if n <= 0 {
                    at_end = true;
                    break;
                }
                filled += n as usize;
            }
            if filled == 0 {
                break;
            }
            image.push(piece, filled);
            if at_end {
                break;
            }
        }
        if image.len == 0 {
            return Ok(None);
        }
        Ok(Some(image))
    }

    /// Split a buffer that some other reader already holds (the raw
    /// readers below the VFS); the buffer's one allocation goes away
    /// with it. An empty buffer is an empty image (a file of no bytes:
    /// the header check of the caller answers ENOEXEC), not a missing
    /// one; `None` says a piece could not be allocated.
    pub fn from_vec(data: &[u8]) -> Option<Self> {
        let mut image = FileImage {
            pieces: Vec::new(),
            len: 0,
        };
        let mut rest = data;
        while !rest.is_empty() {
            let take = rest.len().min(PIECE);
            let mut piece = Self::new_piece()?;
            piece[..take].copy_from_slice(&rest[..take]);
            rest = &rest[take..];
            image.push(piece, take);
        }
        Some(image)
    }

    /// An image from pieces a caller already holds (tests): every piece
    /// but the last must be full.
    pub fn from_pieces(pieces: Vec<Box<[u8]>>) -> Self {
        let len = pieces.iter().map(|p| p.len()).sum();
        FileImage { pieces, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The piece holding the byte at `off`, and the byte's place in it.
    fn place(&self, off: usize) -> (usize, usize) {
        (off / PIECE, off % PIECE)
    }

    /// Whether the bytes [off, off + n) all lie in the image.
    pub fn contains(&self, off: usize, n: usize) -> bool {
        off.checked_add(n).map_or(false, |end| end <= self.len)
    }

    /// Copy the bytes at [off, off + buf.len()) out of the image. The
    /// count is what lies in the image: short past the end, none from
    /// beyond it.
    pub fn read_at(&self, off: usize, buf: &mut [u8]) -> usize {
        let end = off.saturating_add(buf.len()).min(self.len);
        let n = end.saturating_sub(off);
        let (mut i, mut o) = self.place(off);
        let mut done = 0usize;
        while done < n {
            let piece = &self.pieces[i][o..];
            let take = piece.len().min(n - done);
            buf[done..done + take].copy_from_slice(&piece[..take]);
            done += take;
            i += 1;
            o = 0;
        }
        n
    }

    /// Copy [off, off + n) into the fresh address space rooted at
    /// `root`, at `vaddr`: one walk through the page tables a piece.
    pub fn copy_to_user(&self, root: u64, vaddr: u64, off: usize, n: usize) -> bool {
        let (mut i, mut o) = self.place(off);
        let mut done = 0usize;
        while done < n {
            let piece = &self.pieces[i][o..];
            let take = piece.len().min(n - done);
            if !crate::process::edges::exec_copy_user_image(root, vaddr + done as u64, &piece[..take]) {
                return false;
            }
            done += take;
            i += 1;
            o = 0;
        }
        true
    }

    /// The ELF header at the start of the image.
    pub fn ehdr(&self) -> Option<Elf64Ehdr> {
        let mut buf = [0u8; size_of::<Elf64Ehdr>()];
        self.read_at(0, &mut buf);
        Elf64Ehdr::from_bytes(&buf)
    }

    /// Program header `index`: the bounds are the old slice reader's
    /// (the header table must lie inside the image).
    pub fn phdr_at(&self, ehdr: &Elf64Ehdr, index: usize) -> Option<Elf64Phdr> {
        if index >= ehdr.e_phnum as usize {
            return None;
        }
        let off = (ehdr.e_phoff as usize).checked_add(index.checked_mul(size_of::<Elf64Phdr>())?)?;
        if !self.contains(off, size_of::<Elf64Phdr>()) {
            return None;
        }
        let mut buf = [0u8; size_of::<Elf64Phdr>()];
        self.read_at(off, &mut buf);
        crate::safety::bytes::read_at::<Elf64Phdr>(&buf, 0)
    }

    /// The number of program headers, once the whole table is inside the
    /// image (the old `get_program_headers` check).
    pub fn phdr_count(&self, ehdr: &Elf64Ehdr) -> Option<usize> {
        let count = ehdr.e_phnum as usize;
        let end = (ehdr.e_phoff as usize).checked_add(count.checked_mul(size_of::<Elf64Phdr>())?)?;
        if end > self.len {
            return None;
        }
        Some(count)
    }

    /// The path in PT_INTERP, the dynamic loader, without its final NUL
    /// (the old `get_interpreter`: a PT_INTERP that lies outside the
    /// image or names nothing gives no interpreter).
    pub fn interpreter_path(&self, ehdr: &Elf64Ehdr) -> Option<alloc::string::String> {
        let count = self.phdr_count(ehdr)?;
        for i in 0..count {
            let phdr = self.phdr_at(ehdr, i)?;
            if phdr.p_type == ElfPtType::PT_INTERP as u32 {
                let off = phdr.p_offset as usize;
                let size = phdr.p_filesz as usize;
                if !self.contains(off, size) {
                    continue;
                }
                let mut buf = [0u8; 4096];
                let take = size.min(buf.len());
                self.read_at(off, &mut buf[..take]);
                let len = buf[..take].iter().position(|&c| c == 0).unwrap_or(take);
                if len == 0 {
                    continue;
                }
                return core::str::from_utf8(&buf[..len]).ok().map(alloc::string::String::from);
            }
        }
        None
    }
}
