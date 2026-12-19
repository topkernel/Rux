//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
#![forbid(unsafe_code)]
//!
//! The io-service devices of HDF: the kernel side of the interface through
//! which a user process binds a driver service by name
//! (`HdfIoServiceAdapterObtain` in the OH userspace resolves
//! `/dev/hdf/<service name>` and opens it).
//!
//! The reference's shape (drivers/hdf_core, framework/core/adapter/vnode/
//! src/hdf_vnode_adapter.c): a published service is a character device of
//! the "hdf" class, every open file description is a client, and the file
//! takes six ioctls:
//!
//! ```text
//! HDF_WRITE_READ          _IO('b', 1) = 0x6201   a service call
//! HDF_READ_DEV_EVENT      _IO('b', 2) = 0x6202   take the next event
//! HDF_LISTEN_EVENT_START  _IO('b', 3) = 0x6203   the client listens
//! HDF_LISTEN_EVENT_STOP   _IO('b', 4) = 0x6204   stop listening
//! HDF_LISTEN_EVENT_WAKEUP _IO('b', 5) = 0x6205   report readable once
//! HDF_LISTEN_EVENT_EXIT   _IO('b', 6) = 0x6206   report a hangup
//! ```
//!
//! A service call carries `struct HdfWriteReadBuf` (40 bytes: the write
//! size and its consumed count, the write address, the read size and its
//! consumed count, the read address, and the command), and the reply
//! starts with the address of the open file's client followed by what the
//! service writes. The reply has the layout of the reference's raw
//! `HdfSBuf`: every value is padded to a multiple of four bytes.
//!
//! An ioctl of these files returns the HDF status itself, and the C
//! library turns a negative value into errno: `HDF_ERR_NOT_SUPPORT` (-2)
//! reaches the caller as errno 2, and the listener thread of the userspace
//! takes `HDF_DEV_ERR_NODATA` (207) as "no event, poll again".
//!
//! Events reach a listening client from the kernel alone. The two services
//! below draw theirs from USB devices and from power management and
//! framebuffer notifiers; Rux has no USB host-controller driver, no
//! suspend and resume, and no framebuffer notifier, so no event is ever
//! queued, `HDF_READ_DEV_EVENT` answers `HDF_DEV_ERR_NODATA` (what the
//! reference answers when its queues are empty), and poll reports a
//! readable file only for a wakeup and a hangup only after an exit.
//!
//! Without these nodes `HdfIoServiceBind` returns NULL after it has asked
//! the device manager to load the driver and has waited 200 ms. The USB
//! PnP manager of usb_host then returns from its initialization before
//! the listener list is made, and the next listener registration walks a
//! NULL list head (usb_host segfaulted four times in every boot, between
//! 1.8 s and 2.0 s).

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::arch::uaccess_safe as ua;
use crate::fs::dev_t::DevNo;
use crate::fs::event_notify::epoll_notify_file;
use crate::fs::event_notify::poll_events::{POLLERR, POLLHUP, POLLIN};
use crate::fs::file::{File, FileOps};
use crate::process::task::Task;
use crate::process::wait::{WaitQueueEntry, WaitQueueHead};

/// HDF_MAJOR of the reference (adapter/khdf/linux/osal/src/osal_cdev.c).
/// The minors follow the order in which the reference publishes the
/// services: the base host's hdf_kevent first, the USB PnP notification
/// service second.
pub const DEV_HDF_KEVENT: DevNo = DevNo::new(231, 0);
pub const DEV_HDF_USB_PNP_NOTIFY: DevNo = DevNo::new(231, 1);

// The six ioctls of an io-service file (interfaces/inner_api/core/
// hdf_io_service.h).
pub const HDF_WRITE_READ: u32 = 0x6201;
pub const HDF_READ_DEV_EVENT: u32 = 0x6202;
pub const HDF_LISTEN_EVENT_START: u32 = 0x6203;
pub const HDF_LISTEN_EVENT_STOP: u32 = 0x6204;
pub const HDF_LISTEN_EVENT_WAKEUP: u32 = 0x6205;
pub const HDF_LISTEN_EVENT_EXIT: u32 = 0x6206;

// HDF status values as the reference returns them from the ioctl
// (utils/hdf_base.h).
pub const HDF_SUCCESS: i64 = 0;
pub const HDF_FAILURE: i64 = -1;
pub const HDF_ERR_NOT_SUPPORT: i64 = -2;
pub const HDF_ERR_INVALID_PARAM: i64 = -3;
pub const HDF_ERR_IO: i64 = -17;
pub const HDF_DEV_ERR_NO_DEVICE: i64 = -202;
pub const HDF_DEV_ERR_NODATA: i64 = -207;

/// MAX_RW_SIZE of the reference (1024 * 1204).
const MAX_RW_SIZE: u32 = 1024 * 1204;

/// `sizeof(struct HdfWriteReadBuf)`.
const BWR_SIZE: usize = 40;

/// The listening state of a client (HdfVNodeAdapterClient.status).
const CLIENT_RUNNING: u32 = 0;
const CLIENT_LISTENING: u32 = 1;
const CLIENT_STOPPED: u32 = 2;
const CLIENT_EXITED: u32 = 3;

/// `struct HdfWriteReadBuf`: the argument of a service call and of an
/// event read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WriteReadBuf {
    pub write_size: u32,
    pub write_consumed: u32,
    pub write_buffer: u64,
    pub read_size: u32,
    pub read_consumed: u32,
    pub read_buffer: u64,
    pub cmd_code: i32,
}

impl WriteReadBuf {
    pub(crate) fn parse(raw: &[u8; BWR_SIZE]) -> Self {
        let u32_at = |off: usize| u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
        let u64_at = |off: usize| u64::from_le_bytes(raw[off..off + 8].try_into().unwrap());
        Self {
            write_size: u32_at(0),
            write_consumed: u32_at(4),
            write_buffer: u64_at(8),
            read_size: u32_at(16),
            read_consumed: u32_at(20),
            read_buffer: u64_at(24),
            cmd_code: u32_at(32) as i32,
        }
    }

    pub(crate) fn store_into(&self, raw: &mut [u8; BWR_SIZE]) {
        raw[0..4].copy_from_slice(&self.write_size.to_le_bytes());
        raw[4..8].copy_from_slice(&self.write_consumed.to_le_bytes());
        raw[8..16].copy_from_slice(&self.write_buffer.to_le_bytes());
        raw[16..20].copy_from_slice(&self.read_size.to_le_bytes());
        raw[20..24].copy_from_slice(&self.read_consumed.to_le_bytes());
        raw[24..32].copy_from_slice(&self.read_buffer.to_le_bytes());
        raw[32..36].copy_from_slice(&(self.cmd_code as u32).to_le_bytes());
    }
}

/// Append an `int32_t` the way the raw `HdfSBuf` does (every write is
/// padded to HDF_SBUF_ALIGN, four bytes, so an int32 is four bytes).
/// False when the buffer cannot grow (`HdfSbufWriteInt32` returning
/// false).
pub(crate) fn put_i32(reply: &mut Vec<u8>, value: i32) -> bool {
    let bytes = value.to_le_bytes();
    if reply.try_reserve(bytes.len()).is_err() {
        return false;
    }
    reply.extend_from_slice(&bytes);
    true
}

/// Append a `uint64_t`: eight bytes, nothing to pad.
fn put_u64(reply: &mut Vec<u8>, value: u64) -> bool {
    if reply.try_reserve(8).is_err() {
        return false;
    }
    reply.extend_from_slice(&value.to_le_bytes());
    true
}

/// IDeviceIoService of a published driver.
pub(crate) trait Service: Sync {
    /// Dispatch(client, cmd, data, reply). `data` is the caller's write
    /// buffer and `reply` already starts with the client's address.
    fn dispatch(&self, cmd: i32, data: &[u8], reply: &mut Vec<u8>) -> i64;
}

/// /dev/hdf/hdf_kevent (adapter/khdf/linux/manager/src/hdf_kevent.c): the
/// channel through which the kernel reports power and module events to
/// the device manager and to the device hosts. The userspace sends one
/// command through it, KEVENT_COMPLETE_EVENT, which completes the sender
/// of a synchronous event; no event is sent, so there is nothing to
/// complete and every command succeeds.
pub(crate) struct KeventService;

impl Service for KeventService {
    fn dispatch(&self, _cmd: i32, _data: &[u8], _reply: &mut Vec<u8>) -> i64 {
        HDF_SUCCESS
    }
}

/// Commands of UsbPnpNotifyServiceCmd (framework/model/usb/include/
/// hdf_usb_pnp_manage.h; the test commands are compiled out).
const USB_PNP_NOTIFY_ADD_INTERFACE: i32 = 0;
const USB_PNP_NOTIFY_REMOVE_INTERFACE: i32 = 1;
const USB_PNP_NOTIFY_REPORT_INTERFACE: i32 = 2;
const USB_PNP_DRIVER_GETDEVICES: i32 = 20;
const USB_PNP_DRIVER_GET_GADGET_LINK_STATUS: i32 = 42;

/// /dev/hdf/hdf_usb_pnp_notify_service (adapter/khdf/linux/model/usb/
/// host/src/usb_pnp_notify.c). Its device list is filled by the USB bus
/// notifier; with no bus the list stays empty (count 0) and no gadget is
/// attached (link status 0). The reply of every known command ends with
/// INT32_MAX, the end mark the userspace reads for.
pub(crate) struct UsbPnpNotifyService;

impl Service for UsbPnpNotifyService {
    fn dispatch(&self, cmd: i32, _data: &[u8], reply: &mut Vec<u8>) -> i64 {
        let ret = match cmd {
            // The reference wakes the thread that reports the interface
            // to the listeners; the thread looks the interface's device
            // up in its list and gives up when there is none.
            USB_PNP_NOTIFY_ADD_INTERFACE | USB_PNP_NOTIFY_REMOVE_INTERFACE => HDF_SUCCESS,
            // usb_for_each_dev over a bus without devices.
            USB_PNP_NOTIFY_REPORT_INTERFACE => HDF_SUCCESS,
            // UsbPnpGetDevices: the count of the device list.
            USB_PNP_DRIVER_GETDEVICES => {
                if !put_i32(reply, 0) {
                    return HDF_ERR_IO;
                }
                HDF_SUCCESS
            }
            USB_PNP_DRIVER_GET_GADGET_LINK_STATUS => {
                if !put_i32(reply, 0) {
                    return HDF_ERR_IO;
                }
                HDF_SUCCESS
            }
            _ => HDF_ERR_NOT_SUPPORT,
        };
        put_i32(reply, i32::MAX);
        ret
    }
}

/// One open file description of a service (HdfVNodeAdapterClient).
pub struct Client {
    service: &'static dyn Service,
    /// File.file_id: what the epoll notification registry is keyed by.
    file_id: u64,
    status: AtomicU32,
    /// HdfVNodeAdapterClient.wakeup: a wakeup adds one and a poll
    /// report takes one.
    wakeup: AtomicU32,
    /// The poll and select waiters of this file (client->pollWait).
    poll_waitq: WaitQueueHead,
}

impl Client {
    fn new(service: &'static dyn Service, file_id: u64) -> Self {
        Self {
            service,
            file_id,
            status: AtomicU32::new(CLIENT_RUNNING),
            wakeup: AtomicU32::new(0),
            poll_waitq: WaitQueueHead::new(),
        }
    }

    fn status(&self) -> u32 {
        self.status.load(Ordering::Acquire)
    }

    /// wake_up_interruptible(&client->pollWait): the poll and select
    /// waiters of this file, and the epoll instances watching it.
    fn wake(&self) {
        epoll_notify_file(self.file_id);
        self.poll_waitq.wake_up_all();
    }
}

/// The open file's client (the Arc hdf_open installed in the File).
fn client_of(file: &File) -> Option<&Client> {
    crate::fs::edges::file_privdata_arc_ref::<Client>(file)
}

/// What poll reports for a client in `status` with `wakeup` wakeups
/// pending (HdfVNodeAdapterPoll): the mask and the wakeup count after the
/// report. An exit is a hangup; otherwise a pending wakeup is one
/// readable report, and the report spends it.
pub(crate) fn poll_report(status: u32, wakeup: u32) -> (u16, u32) {
    if status == CLIENT_EXITED {
        (POLLHUP, wakeup)
    } else if wakeup > 0 {
        (POLLIN, wakeup - 1)
    } else {
        (0, wakeup)
    }
}

fn hdf_open(file: &File) -> i32 {
    let devno = match file
        .get_inode()
        .and_then(|inode| crate::fs::edges::privdata_ref::<crate::fs::devfs::DevfsEntry>(inode))
    {
        Some(entry) => entry.devno,
        None => return crate::errno::Errno::NoSuchDevice.as_neg_i32(),
    };
    let service: &'static dyn Service = if devno == DEV_HDF_KEVENT {
        &KeventService
    } else if devno == DEV_HDF_USB_PNP_NOTIFY {
        &UsbPnpNotifyService
    } else {
        return crate::errno::Errno::NoSuchDevice.as_neg_i32();
    };
    let client = Arc::new(Client::new(service, file.file_id));
    // Ownership of the Arc moves into the File; hdf_close takes it back.
    file.set_private_data(Arc::into_raw(client) as *mut u8);
    0
}

fn hdf_close(file: &File) -> i32 {
    // Reclaim the Arc installed by hdf_open.
    drop(crate::fs::edges::file_privdata_arc_take::<Client>(file));
    0
}

fn hdf_poll(file: &File, _events: u16) -> u16 {
    let Some(client) = client_of(file) else {
        return POLLERR;
    };
    let wakeup = client.wakeup.load(Ordering::Acquire);
    let (mask, left) = poll_report(client.status(), wakeup);
    if left != wakeup && client.wakeup.compare_exchange(wakeup, left, Ordering::AcqRel, Ordering::Acquire).is_err() {
        // Another poll report spent the wakeup first.
        return mask & !POLLIN;
    }
    mask
}

/// HdfVNodeAdapterServCall: a service call.
fn service_call(client: &Client, arg: usize) -> i64 {
    if arg == 0 {
        return HDF_ERR_INVALID_PARAM;
    }
    let mut raw = [0u8; BWR_SIZE];
    if ua::copy_in(&mut raw, arg) != 0 {
        return HDF_FAILURE;
    }
    let mut bwr = WriteReadBuf::parse(&raw);
    if bwr.write_size > MAX_RW_SIZE || bwr.read_size > MAX_RW_SIZE {
        return HDF_ERR_INVALID_PARAM;
    }
    let mut data = Vec::new();
    if bwr.write_size != 0 {
        if data.try_reserve_exact(bwr.write_size as usize).is_err() {
            return HDF_FAILURE;
        }
        data.resize(bwr.write_size as usize, 0);
        if ua::copy_in(&mut data, bwr.write_buffer as usize) != 0 {
            return HDF_FAILURE;
        }
    }
    let mut reply = Vec::new();
    put_u64(&mut reply, client as *const Client as u64);
    let mut ret = client.service.dispatch(bwr.cmd_code, &data, &mut reply);
    if bwr.read_size != 0 && !reply.is_empty() {
        // HdfSbufCopyToUser: a reply that does not fit and a copy that
        // fails are both HDF_ERR_IO for the caller.
        if (bwr.read_size as usize) < reply.len() {
            return HDF_ERR_IO;
        }
        if ua::copy_out(bwr.read_buffer as usize, &reply) != 0 {
            return HDF_ERR_IO;
        }
    }
    bwr.read_consumed = reply.len() as u32;
    bwr.store_into(&mut raw);
    if ua::copy_out(arg, &raw) != 0 {
        ret = HDF_FAILURE;
    }
    ret
}

/// HdfVNodeAdapterReadDevEvent: the argument is checked the way the
/// reference checks it, and then its event queues are empty.
fn read_dev_event(arg: usize) -> i64 {
    if arg == 0 {
        return HDF_ERR_INVALID_PARAM;
    }
    let mut raw = [0u8; BWR_SIZE];
    if ua::copy_in(&mut raw, arg) != 0 {
        return HDF_FAILURE;
    }
    let bwr = WriteReadBuf::parse(&raw);
    if bwr.read_size > MAX_RW_SIZE {
        return HDF_ERR_INVALID_PARAM;
    }
    HDF_DEV_ERR_NODATA
}

/// The ioctls of an io-service file (HdfVNodeAdapterIoctl). None when the
/// file is not one of them.
pub fn hdf_file_ioctl(file: &File, request: u32, arg: usize) -> Option<i64> {
    let ops = file.get_ops()?;
    if !core::ptr::eq(ops as *const FileOps, &HDF_OPS as *const FileOps) {
        return None;
    }
    let Some(client) = client_of(file) else {
        return Some(HDF_DEV_ERR_NO_DEVICE);
    };
    Some(match request {
        HDF_WRITE_READ => service_call(client, arg),
        HDF_READ_DEV_EVENT => read_dev_event(arg),
        HDF_LISTEN_EVENT_START => {
            client.status.store(CLIENT_LISTENING, Ordering::Release);
            HDF_SUCCESS
        }
        HDF_LISTEN_EVENT_STOP => {
            client.status.store(CLIENT_STOPPED, Ordering::Release);
            client.wake();
            HDF_SUCCESS
        }
        HDF_LISTEN_EVENT_WAKEUP => {
            if client.status() == CLIENT_LISTENING {
                client.wakeup.fetch_add(1, Ordering::AcqRel);
                client.wake();
            }
            HDF_SUCCESS
        }
        HDF_LISTEN_EVENT_EXIT => {
            client.status.store(CLIENT_EXITED, Ordering::Release);
            client.wake();
            HDF_SUCCESS
        }
        _ => HDF_FAILURE,
    })
}

/// Register `task` on the client's poll wait queue.
pub fn hdf_poll_wait(file: &File, task: *mut Task) -> bool {
    match client_of(file) {
        Some(client) => {
            client.poll_waitq.add(WaitQueueEntry::new(task, false));
            true
        }
        None => false,
    }
}

/// Remove a registration added by hdf_poll_wait.
pub fn hdf_poll_unwait(file: &File, task: *mut Task) {
    if let Some(client) = client_of(file) {
        client.poll_waitq.remove(task);
    }
}

/// File operations of the io-service devices (the reference's
/// OsalCdevOps of the vnode adapter: open, release, ioctl, poll).
pub static HDF_OPS: FileOps = FileOps::builder()
    .open(hdf_open)
    .close(hdf_close)
    .poll(hdf_poll)
    .build();
