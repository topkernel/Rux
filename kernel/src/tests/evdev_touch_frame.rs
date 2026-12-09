//! The touchscreen node carries a contact only while the button is down.
//!
//! The node speaks protocol A (no ABS_MT_SLOT), and protocol A has no
//! hover: a frame is a contact when it holds a position and the
//! SYN_MT_REPORT that closes the contact. libinput begins a touch for
//! every contact of such a device. Until 2026-12-08 the mirror put the
//! marker into every frame of the node, so the first pointer move
//! without a button began a touch that nothing ended. A pointer that
//! reports no position (a relative mouse) has no contact to carry: until
//! 2026-12-09 its button opened one at (0, 0).
//!
//! The tests below feed pointer events to `push_input_event` and read
//! what the touchscreen node queues for an open file (every open file
//! description of a node has its own queue).

use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use crate::drivers::input::event::{
    InputEvent, ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_X, ABS_Y, BTN_LEFT, BTN_TOUCH, EV_ABS,
    EV_KEY, EV_SYN, SYN_MT_REPORT, SYN_REPORT,
};
use crate::drivers::input::evdev::{push_input_event, EvdevClient, EVDEV_TOUCHSCREEN};
use crate::fs::dev_t::DEV_EVDEV_TOUCHSCREEN;
use super::{test_fail, test_group_start, test_pass};

/// The file identity of the reader the tests open on the node.
const READER_FILE_ID: u64 = 0x7e5d_0001;

/// (type, code, value)
type Ev = (u16, u16, i32);

fn ev(type_: u16, code: u16, value: i32) -> InputEvent {
    InputEvent {
        type_,
        code,
        value,
        ..InputEvent::default()
    }
}

/// Feed pointer events to the input layer and return what the
/// touchscreen node queued for `reader`.
fn feed(reader: &EvdevClient, events: &[Ev]) -> Vec<Ev> {
    for (type_, code, value) in events {
        push_input_event(true, ev(*type_, *code, *value));
    }
    let mut queued = Vec::new();
    while let Some(event) = reader.take_event() {
        queued.push((event.type_, event.code, event.value));
    }
    queued
}

fn position(x: i32, y: i32) -> Vec<Ev> {
    vec![
        (EV_ABS, ABS_MT_POSITION_X, x),
        (EV_ABS, ABS_MT_POSITION_Y, y),
    ]
}

fn check(name: &str, got: Vec<Ev>, expected: &[Ev]) -> bool {
    if got.as_slice() == expected {
        test_pass(name);
        true
    } else {
        test_fail(name, &format!("queued {:?}, expected {:?}", got, expected));
        false
    }
}

pub fn test_touchscreen_frames() {
    test_group_start("evdev touchscreen frames");
    crate::drivers::input::evdev::init_touch_twin_for_tests();
    let Some(touchscreen) = EVDEV_TOUCHSCREEN.get() else {
        test_fail("evdev touchscreen frames", "no touchscreen device");
        return;
    };
    let reader = Arc::new(EvdevClient::new(DEV_EVDEV_TOUCHSCREEN, READER_FILE_ID));
    touchscreen.attach_client(reader.clone());
    let syn: Ev = (EV_SYN, SYN_REPORT, 0);
    let marker: Ev = (EV_SYN, SYN_MT_REPORT, 0);
    let empty: [Ev; 0] = [];

    // A pointer that reported no position (a relative mouse): its button
    // is not a contact. This comes first, before any position is known.
    let got = feed(&reader, &[
        (EV_KEY, BTN_LEFT, 1),
        syn,
        (EV_KEY, BTN_LEFT, 0),
        syn,
    ]);
    let quiet = check(
        "the button of a pointer that reported no position queues nothing",
        got,
        &empty,
    );
    if !quiet {
        touchscreen.detach_client(READER_FILE_ID);
        return; // the button state is unknown from here on
    }

    let got = feed(&reader, &[(EV_ABS, ABS_X, 100), (EV_ABS, ABS_Y, 200), syn]);
    check("a frame with the button up queues nothing", got, &empty);

    let mut expected = position(100, 200);
    expected.extend([(EV_KEY, BTN_TOUCH, 1), marker, syn]);
    let got = feed(&reader, &[
        (EV_ABS, ABS_X, 100),
        (EV_ABS, ABS_Y, 200),
        (EV_KEY, BTN_LEFT, 1),
        syn,
    ]);
    let opened = check("the frame that presses the button opens a contact", got, &expected);
    if !opened {
        touchscreen.detach_client(READER_FILE_ID);
        return; // the button state is unknown from here on
    }

    let mut expected = position(300, 400);
    expected.extend([marker, syn]);
    let got = feed(&reader, &[(EV_ABS, ABS_X, 300), (EV_ABS, ABS_Y, 400), syn]);
    check("a frame with the button down carries the contact", got, &expected);

    let got = feed(&reader, &[(EV_KEY, BTN_LEFT, 0), syn]);
    check(
        "the frame that releases the button ends the contact",
        got,
        &[(EV_KEY, BTN_TOUCH, 0), syn],
    );

    let got = feed(&reader, &[(EV_ABS, ABS_X, 500), (EV_ABS, ABS_Y, 600), syn]);
    check("after the release a frame queues nothing", got, &empty);

    let mut expected = position(500, 600);
    expected.extend([(EV_KEY, BTN_TOUCH, 1), marker, syn]);
    let got = feed(&reader, &[(EV_KEY, BTN_TOUCH, 1), syn]);
    let reopened = check(
        "a press without a position in its frame opens at the last position",
        got,
        &expected,
    );
    if !reopened {
        touchscreen.detach_client(READER_FILE_ID);
        return;
    }

    let got = feed(&reader, &[(EV_KEY, BTN_TOUCH, 0), syn]);
    check(
        "BTN_TOUCH ends the contact as BTN_LEFT does",
        got,
        &[(EV_KEY, BTN_TOUCH, 0), syn],
    );
    touchscreen.detach_client(READER_FILE_ID);
}
