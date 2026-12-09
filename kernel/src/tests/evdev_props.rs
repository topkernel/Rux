//! An input device carries its property bitmap everywhere the reference
//! kernel prints it: EVIOCGPROP, the uevent's PROP= line and the
//! `properties` attribute. The touchscreen is a direct-input device
//! (INPUT_PROP_DIRECT, bit 1); that bit is what the input device
//! classification of udev, and the copy of it in the OH image, read to
//! tell a touchscreen from an absolute pointer. Bit 0 is
//! INPUT_PROP_POINTER: the value is checked exactly, so a bitmap with
//! the wrong bit set fails.
//!
//! Before 2026-12-08 every device reported an empty bitmap: the image's
//! input service tagged the touchscreen as a mouse, and libinput closed
//! its event node again right after opening it.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use crate::drivers::input::evdev::{
    sysfs_registration, EVDEV_KEYBOARD, EVDEV_POINTER, EVDEV_TOUCHSCREEN,
};
use crate::fs::dev_t::{DEV_EVDEV_KEYBOARD, DEV_EVDEV_POINTER, DEV_EVDEV_TOUCHSCREEN};
use super::{test_fail, test_group_start, test_pass};

const NAME_BIT: &str = "the touchscreen is a direct-input device";
const NAME_UEVENT: &str = "the input device uevent carries its property bitmap";
const NAME_ATTR: &str = "the properties attribute carries the property bitmap";

/// The PROP= bitmap string the sysfs registration builds for a device.
fn registered_prop(input_name: &str, event_name: &str, devno: crate::fs::dev_t::DevNo, slot: Option<&'static crate::drivers::input::evdev::EvdevDevice>) -> Option<String> {
    slot.map(|dev| sysfs_registration(input_name, event_name, devno, dev).prop)
}

fn read_file(path: &str) -> Result<String, i32> {
    let fd = crate::fs::file_open(path, crate::fs::FileFlags::O_RDONLY, 0).map_err(|e| e as i32)?;
    let mut buf = vec![0u8; 2048];
    let len = buf.len();
    let read = crate::fs::vfs::file_read(fd, &mut buf, len);
    let _ = crate::fs::file_close(fd);
    read.and_then(|n| {
        String::from_utf8(buf[..n].to_vec())
            .map_err(|_| crate::errno::Errno::InvalidArgument.as_neg_i32())
    })
}

pub fn test_input_device_property_bitmap() {
    test_group_start("evdev property bitmap");
    crate::drivers::input::evdev::init_touch_twin_for_tests();

    // The three devices in registration order: keyboard, pointer,
    // touchscreen.
    let keyboard = registered_prop("input0", "event0", DEV_EVDEV_KEYBOARD, EVDEV_KEYBOARD.get());
    let pointer = registered_prop("input1", "event1", DEV_EVDEV_POINTER, EVDEV_POINTER.get());
    let touchscreen = registered_prop("input2", "event2", DEV_EVDEV_TOUCHSCREEN, EVDEV_TOUCHSCREEN.get());
    match (keyboard, pointer, touchscreen) {
        (Some(k), Some(p), Some(t)) if k == "0" && p == "0" && t == "2" => test_pass(NAME_BIT),
        (k, p, t) => test_fail(
            NAME_BIT,
            &format!("PROP= keyboard {:?} / pointer {:?} / touchscreen {:?} (0 / 0 / 2)", k, p, t),
        ),
    }

    let mut uevent_ok = true;
    let mut uevent_detail = Vec::new();
    for (input, expected) in [("input0", "PROP=0\n"), ("input1", "PROP=0\n"), ("input2", "PROP=2\n")] {
        let path = format!("/sys/devices/virtual/input/{}/uevent", input);
        match read_file(&path) {
            Ok(text) => {
                let has = text.lines().any(|line| format!("{}\n", line) == expected);
                uevent_detail.push(format!("{}: {}", input, if has { expected.trim_end() } else { "other value" }));
                uevent_ok &= has;
            }
            Err(e) => {
                uevent_detail.push(format!("{}: read failed {}", path, e));
                uevent_ok = false;
            }
        }
    }
    if uevent_ok {
        test_pass(NAME_UEVENT);
    } else {
        test_fail(NAME_UEVENT, &uevent_detail.join("; "));
    }

    let mut attr_ok = true;
    let mut attr_detail = Vec::new();
    for (input, expected) in [("input0", "0\n"), ("input2", "2\n")] {
        let path = format!("/sys/devices/virtual/input/{}/properties", input);
        match read_file(&path) {
            Ok(text) if text == expected => {}
            Ok(text) => {
                attr_detail.push(format!("{} reads {:?}", path, text));
                attr_ok = false;
            }
            Err(e) => {
                attr_detail.push(format!("{}: read failed {}", path, e));
                attr_ok = false;
            }
        }
    }
    if attr_ok {
        test_pass(NAME_ATTR);
    } else {
        test_fail(NAME_ATTR, &attr_detail.join("; "));
    }
}
