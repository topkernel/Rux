//! `/proc/[pid]/pagemap`: one 8-byte entry for every virtual page.
//!
//! The file keeps no content. A read makes the entries it is asked for
//! from the page tables of the target task at that moment (proc
//! pagemap.txt): bit 63 says the page is in the table, bit 61 says it is
//! a file page, and bits 0 to 54 carry the frame number, which only a
//! reader who held CAP_SYS_ADMIN when the file was opened sees. The
//! position and the length must be multiples of 8. SEEK_SET and SEEK_CUR
//! place the position anywhere (`mem_lseek`); the entries past the top of
//! the address space are the end of the file (`pagemap_read`).
//!
//! LTP mmap12 maps a file with MAP_POPULATE and reads the entries of the
//! mapping; the file did not exist here.

use alloc::boxed::Box;
use alloc::sync::Arc;

use crate::fs::file::{File, FileOps};
use crate::mm::mm_struct::AddressSpace;

const ENTRY_BYTES: u64 = core::mem::size_of::<u64>() as u64;
const PM_PRESENT: u64 = 1 << 63;
const PM_FILE: u64 = 1 << 61;
const PFN_MASK: u64 = (1 << 55) - 1;

/// What an open description keeps: the address space it opened, as the
/// reference keeps the `mm_struct` of the target.
struct PagemapFile {
    mm: Arc<AddressSpace>,
    /// The opener held CAP_SYS_ADMIN: the entries carry frame numbers.
    show_pfn: bool,
}

pub(crate) const MODE: u32 = 0o400;

/// Open: the address space of the task, for a reader who may read it.
pub(crate) fn open(pid: u64) -> Result<*mut u8, i32> {
    if !super::pid::environ_access_allowed(pid) {
        return Err(-(crate::errno::Errno::PermissionDenied as i32));
    }
    let task = if crate::process::current_pid() as u64 == pid {
        crate::process::current_task()
    } else {
        crate::process::find_task_by_pid(pid as u32)
    };
    let task = task.ok_or(-(crate::errno::Errno::NoSuchProcess as i32))?;
    let mm = task.address_space_arc().ok_or(-(crate::errno::Errno::NoSuchProcess as i32))?;
    let state = Box::new(PagemapFile {
        mm,
        show_pfn: crate::security::capable(crate::security::CAP_SYS_ADMIN),
    });
    Ok(Box::into_raw(state) as *mut u8)
}

pub(crate) fn close(file: &File) -> i32 {
    // The pointer was made by `open` (the only writer of the description's
    // private data, and the description is closing).
    let Some(ptr) = file.get_private_data().map(|p| p as *mut PagemapFile) else {
        return 0;
    };
    if !ptr.is_null() {
        // SAFETY: see above; the box is dropped once.
        unsafe { drop(Box::from_raw(ptr)) };
        file.set_private_data(core::ptr::null_mut());
    }
    0
}

/// The entry of one page: 0 when the page is not in the table.
fn entry(root_ppn: u64, va: u64, show_pfn: bool) -> u64 {
    // The walk is read-only and answers the page holding `va`, with the
    // offset inside a large leaf folded in.
    let Some((ppn, _pte)) = crate::arch::mm::mm_ops::PageTableWalker::walk(root_ppn, va) else {
        return 0;
    };
    let mut e = PM_PRESENT;
    use crate::mm::page_desc::{page_desc, PageFlag};
    // A page that is not anonymous is a file page (a page without a
    // descriptor is neither).
    if let Some(page) = page_desc(ppn as usize) {
        if !page.test_flag(PageFlag::Anonymous) {
            e |= PM_FILE;
        }
    }
    if show_pfn {
        e |= (ppn as u64) & PFN_MASK;
    }
    e
}

fn pagemap_read(file: &File, buf: &mut [u8]) -> isize {
    let Some(state) = crate::fs::edges::file_privdata_ref::<PagemapFile>(file) else {
        return -9; // EBADF
    };
    let pos = file.get_pos();
    // The reference refuses a position or a length that is not a multiple
    // of the entry size.
    if pos % ENTRY_BYTES != 0 || (buf.len() as u64) % ENTRY_BYTES != 0 {
        return -22; // EINVAL
    }
    if buf.is_empty() {
        return 0;
    }
    // Past the top of the address space the file ends.
    let limit_vpn = (crate::arch::mm::user_addr::TASK_SIZE as u64) >> 12;
    let first_vpn = pos / ENTRY_BYTES;
    if first_vpn >= limit_vpn {
        return 0;
    }
    let count = core::cmp::min(buf.len() as u64 / ENTRY_BYTES, limit_vpn - first_vpn);
    let root_ppn = state.mm.root_ppn();
    let mut written = 0usize;
    for i in 0..count {
        let e = entry(root_ppn, (first_vpn + i) << 12, state.show_pfn);
        buf[written..written + 8].copy_from_slice(&e.to_le_bytes());
        written += 8;
    }
    file.set_pos(pos + count * ENTRY_BYTES);
    written as isize
}

fn pagemap_lseek(file: &File, offset: isize, whence: i32) -> isize {
    if crate::fs::edges::file_privdata_ref::<PagemapFile>(file).is_none() {
        return -9; // EBADF
    }
    // mem_lseek: SEEK_SET and SEEK_CUR place the position, every other
    // whence is EINVAL (there is no end to seek from).
    let new = match whence {
        0 => Some(offset as i128),
        1 => (file.get_pos() as i128).checked_add(offset as i128),
        _ => None,
    };
    match new {
        Some(n) if n >= 0 => {
            file.set_pos(n as u64);
            file.get_pos() as isize
        }
        _ => -22, // EINVAL
    }
}

pub static PROC_PAGEMAP_OPS: FileOps = FileOps::builder()
    .read(pagemap_read)
    .lseek(pagemap_lseek)
    .close(close)
    .build();

