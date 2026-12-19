//! The io-service devices of HDF: the argument of a service call, the
//! reply of the USB PnP notification service, and what poll reports for
//! a listening client.
//!
//! Before 2026-12-19 the nodes did not exist, `HdfIoServiceBind` of the
//! OH userspace returned NULL, and usb_host segfaulted in
//! `DdkListenerMgrAdd` four times in every boot.

use alloc::vec::Vec;

use crate::drivers::hdf_service::{
    poll_report, put_i32, Service, UsbPnpNotifyService, WriteReadBuf, HDF_ERR_NOT_SUPPORT,
    HDF_SUCCESS,
};
use crate::fs::event_notify::poll_events::{POLLHUP, POLLIN};

const NAME_ARG: &str = "a service call's argument is read field by field";
const NAME_BACK: &str = "the consumed count goes back to the caller in place";
const NAME_I32: &str = "an int32 of a reply is four bytes";
const NAME_EMPTY: &str = "the USB PnP service reports no device";
const NAME_STATUS: &str = "the USB PnP service reports no gadget";
const NAME_KNOWN: &str = "the interface commands answer with the end mark only";
const NAME_UNKNOWN: &str = "an unknown command is not supported";
const NAME_POLL_IDLE: &str = "a listening client without a wakeup is not readable";
const NAME_POLL_WAKE: &str = "a wakeup is one readable report";
const NAME_POLL_HUP: &str = "a client after an exit reports a hangup";

pub fn test_hdf_service() {
    // Test 1: struct HdfWriteReadBuf: writeSize at 0, writeBuffer at 8,
    // readSize at 16, cmdCode at 32.
    let mut raw = [0u8; 40];
    raw[0..4].copy_from_slice(&12u32.to_le_bytes());
    raw[8..16].copy_from_slice(&0x7fff_1234u64.to_le_bytes());
    raw[16..20].copy_from_slice(&256u32.to_le_bytes());
    raw[24..32].copy_from_slice(&0x7fff_5678u64.to_le_bytes());
    raw[32..36].copy_from_slice(&20i32.to_le_bytes());
    let bwr = WriteReadBuf::parse(&raw);
    test_assert!(
        bwr == WriteReadBuf {
            write_size: 12,
            write_consumed: 0,
            write_buffer: 0x7fff_1234,
            read_size: 256,
            read_consumed: 0,
            read_buffer: 0x7fff_5678,
            cmd_code: 20,
        },
        NAME_ARG
    );

    // Test 2: readConsumed (at 20) is the field the service call writes
    // back; the other fields stay as the caller left them.
    let mut back = [0u8; 40];
    let mut sent = bwr;
    sent.read_consumed = 16;
    sent.store_into(&mut back);
    test_assert_eq!(&back[20..24], &16u32.to_le_bytes()[..], NAME_BACK);
    test_assert!(back[0..20] == raw[0..20] && back[24..40] == raw[24..40], NAME_BACK);

    // Test 3: HDF_SBUF_ALIGN is four, so an int32 takes four bytes.
    let mut reply = Vec::new();
    test_assert!(put_i32(&mut reply, -1) && put_i32(&mut reply, i32::MAX), NAME_I32);
    test_assert!(reply == [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f], NAME_I32);

    // Test 4: USB_PNP_DRIVER_GETDEVICES (20): the count of the device
    // list, then the end mark.
    let mut reply = Vec::new();
    test_assert_eq!(UsbPnpNotifyService.dispatch(20, &[], &mut reply), HDF_SUCCESS, NAME_EMPTY);
    test_assert!(reply == [0, 0, 0, 0, 0xff, 0xff, 0xff, 0x7f], NAME_EMPTY);

    // Test 5: USB_PNP_DRIVER_GET_GADGET_LINK_STATUS (42): the link
    // status, then the end mark.
    let mut reply = Vec::new();
    test_assert_eq!(UsbPnpNotifyService.dispatch(42, &[], &mut reply), HDF_SUCCESS, NAME_STATUS);
    test_assert!(reply == [0, 0, 0, 0, 0xff, 0xff, 0xff, 0x7f], NAME_STATUS);

    // Test 6: add, remove and report interface succeed and write the end
    // mark only.
    for cmd in [0i32, 1, 2] {
        let mut reply = Vec::new();
        test_assert_eq!(UsbPnpNotifyService.dispatch(cmd, &[0u8; 24], &mut reply), HDF_SUCCESS, NAME_KNOWN);
        test_assert!(reply == [0xff, 0xff, 0xff, 0x7f], NAME_KNOWN);
    }

    // Test 7: any other command is HDF_ERR_NOT_SUPPORT, and the end mark
    // is written all the same.
    let mut reply = Vec::new();
    test_assert_eq!(UsbPnpNotifyService.dispatch(5, &[], &mut reply), HDF_ERR_NOT_SUPPORT, NAME_UNKNOWN);
    test_assert!(reply == [0xff, 0xff, 0xff, 0x7f], NAME_UNKNOWN);

    // Test 8: a client without a wakeup reports nothing.
    test_assert_eq!(poll_report(1, 0), (0, 0), NAME_POLL_IDLE);
    test_assert_eq!(poll_report(0, 0), (0, 0), NAME_POLL_IDLE);

    // Test 9: a wakeup is one readable report and is spent by it.
    test_assert_eq!(poll_report(1, 1), (POLLIN, 0), NAME_POLL_WAKE);
    test_assert_eq!(poll_report(1, 3), (POLLIN, 2), NAME_POLL_WAKE);
    test_assert_eq!(poll_report(0, 1), (POLLIN, 0), NAME_POLL_WAKE);

    // Test 10: a client after LISTEN_EVENT_EXIT reports a hangup and
    // keeps a wakeup it still holds.
    test_assert_eq!(poll_report(3, 0), (POLLHUP, 0), NAME_POLL_HUP);
    test_assert_eq!(poll_report(3, 2), (POLLHUP, 2), NAME_POLL_HUP);
}
