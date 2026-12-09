//! EVIOCGABS names every axis up to ABS_MAX.
//!
//! The dispatch took axes 0..7 only, so the multitouch axes the
//! touchscreen declares (ABS_MT_POSITION_X and ABS_MT_POSITION_Y, 0x35
//! and 0x36) answered ENOTTY. libevdev reads the absinfo of every axis
//! a device declares and gives the device up on the first failure; the
//! input service of the OH image therefore closed the touchscreen's
//! event node again right after opening it, while the pointer (ABS_X
//! and ABS_Y only) stayed open.
//!
//! The tests below call the two halves of the request that need no user
//! buffer: the decode of the request into an axis, and the record the
//! device answers for it. The copy to the caller is the common
//! `copy_out`.

use alloc::format;
use crate::drivers::input::evdev::{
    eviocgabs_axis, EVDEV_KEYBOARD, EVDEV_POINTER, EVDEV_TOUCHSCREEN,
};
use super::{test_fail, test_group_start, test_pass, test_skip};

const ABS_MAX: u32 = 0x3f;
const ABS_MT_POSITION_X: u32 = 0x35;
const ABS_MT_POSITION_Y: u32 = 0x36;

const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;

/// EVIOCGABS(abs): _IOR('E', 0x40 + abs, struct input_absinfo).
fn eviocgabs(axis: u32) -> u32 {
    (IOC_READ << 30) | (24 << 16) | (b'E' as u32) << 8 | (0x40 + axis)
}

/// EVIOCSABS(abs): _IOW('E', 0xc0 + abs, struct input_absinfo).
fn eviocsabs(axis: u32) -> u32 {
    (IOC_WRITE << 30) | (24 << 16) | (b'E' as u32) << 8 | (0xc0 + axis)
}

/// EVIOCGBIT(ev, len): _IOR('E', 0x20 + ev, len).
fn eviocgbit(ev: u32, len: u32) -> u32 {
    (IOC_READ << 30) | (len << 16) | (b'E' as u32) << 8 | (0x20 + ev)
}

fn decode_check(name: &str, cmd: u32, want: Option<u32>) -> bool {
    match (eviocgabs_axis(cmd), want) {
        (a, b) if a == b => {
            test_pass(name);
            true
        }
        (a, b) => {
            test_fail(name, &format!("request {:#x} names {:?}, expected {:?}", cmd, a, b));
            false
        }
    }
}

pub fn test_evdev_absinfo_request() {
    test_group_start("evdev absinfo request");
    crate::drivers::input::evdev::init_touch_twin_for_tests();

    // The decode: every axis of the touchscreen, the last one, and the
    // requests that are not absinfo reads.
    decode_check("EVIOCGABS of ABS_X names axis 0", eviocgabs(0), Some(0));
    decode_check(
        "EVIOCGABS of ABS_MT_POSITION_X names the axis",
        eviocgabs(ABS_MT_POSITION_X),
        Some(ABS_MT_POSITION_X),
    );
    decode_check(
        "EVIOCGABS of ABS_MT_POSITION_Y names the axis",
        eviocgabs(ABS_MT_POSITION_Y),
        Some(ABS_MT_POSITION_Y),
    );
    decode_check("EVIOCGABS of ABS_MAX names the axis", eviocgabs(ABS_MAX), Some(ABS_MAX));
    decode_check("EVIOCGABS of the first axis past ABS_MAX is no absinfo", eviocgabs(ABS_MAX + 1), None);
    decode_check("EVIOCSABS is no absinfo read", eviocsabs(ABS_MT_POSITION_X), None);
    // EVIOCGBIT(ev, len) runs 0x20 + ev up to EV_MAX (0x1f): the last
    // of them is the request right below the first absinfo one.
    decode_check("EVIOCGBIT of the last event type is no absinfo read", eviocgbit(0x1f, 96), None);

    // The records of the three devices.
    let (Some(keyboard), Some(pointer), Some(touchscreen)) = (
        EVDEV_KEYBOARD.get(),
        EVDEV_POINTER.get(),
        EVDEV_TOUCHSCREEN.get(),
    ) else {
        test_skip("the absinfo records of the devices", "evdev devices are not registered");
        return;
    };

    if keyboard.absinfo_of(0).is_none() {
        test_pass("a device without absolute axes has no absinfo");
    } else {
        test_fail("a device without absolute axes has no absinfo", "the keyboard answers a record");
    }

    match (pointer.absinfo_of(0), pointer.absinfo_of(1)) {
        (Some(x), Some(y)) if x.maximum > x.minimum && y.maximum > y.minimum => {
            test_pass("the pointer answers a range for ABS_X and ABS_Y");
        }
        (x, y) => test_fail(
            "the pointer answers a range for ABS_X and ABS_Y",
            &format!("ABS_X {:?}, ABS_Y {:?}", x, y),
        ),
    }

    match (touchscreen.absinfo_of(ABS_MT_POSITION_X), touchscreen.absinfo_of(ABS_MT_POSITION_Y)) {
        (Some(x), Some(y)) if x.minimum == 0 && x.maximum == 32767 && y.minimum == 0 && y.maximum == 32767 => {
            test_pass("the touchscreen answers a range for both multitouch position axes");
        }
        (x, y) => test_fail(
            "the touchscreen answers a range for both multitouch position axes",
            &format!("ABS_MT_POSITION_X {:?}, ABS_MT_POSITION_Y {:?}", x, y),
        ),
    }

    match touchscreen.absinfo_of(0x2f) {
        Some(info) if info == crate::drivers::input::evdev::InputAbsinfo::default() => {
            test_pass("an axis without a record reads zeros");
        }
        other => test_fail("an axis without a record reads zeros", &format!("ABS_MT_SLOT {:?}", other)),
    }
}
