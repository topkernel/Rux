//! Damage rectangles of a framebuffer: what MODE_DIRTYFB hands over.
//!
//! The X server reports the changed rectangles of its shadow buffer one
//! clip at a time; the driver shows their union, cut to the framebuffer
//! (the reference's drm_atomic_helper_dirtyfb). A clip is
//! `struct drm_clip_rect`: u16 fields, the right and bottom edges
//! exclusive.

use alloc::format;
use crate::drivers::drm::{dirty_union, DamageRect};
use super::{test_fail, test_group_start, test_pass};

fn rect(x: u32, y: u32, width: u32, height: u32) -> DamageRect {
    DamageRect { x, y, width, height }
}

fn same(name: &str, got: Option<DamageRect>, expected: DamageRect) {
    match got {
        Some(r) if r == expected => test_pass(name),
        Some(r) => test_fail(
            name,
            &format!(
                "got ({}, {}, {}, {}), expected ({}, {}, {}, {})",
                r.x, r.y, r.width, r.height, expected.x, expected.y, expected.width, expected.height
            ),
        ),
        None => test_fail(name, "nothing is left of the rectangle"),
    }
}

fn gone(name: &str, got: Option<DamageRect>) {
    if got.is_none() {
        test_pass(name);
    } else {
        test_fail(name, "a rectangle is left");
    }
}

pub fn test_drm_damage() {
    test_group_start("drm damage rectangles");
    let frame = rect(0, 0, 1280, 800);

    same("a clip inside the framebuffer is kept whole", rect(10, 20, 30, 40).clip_to(frame), rect(10, 20, 30, 40));
    same(
        "a clip over the right and bottom edges is cut to the framebuffer",
        rect(1270, 790, 30, 40).clip_to(frame),
        rect(1270, 790, 10, 10),
    );
    same(
        "a clip that holds the framebuffer leaves the framebuffer",
        frame.clip_to(rect(10, 10, 20, 20)),
        rect(10, 10, 20, 20),
    );
    gone("a clip right of the framebuffer is dropped", rect(1300, 10, 5, 5).clip_to(frame));
    gone("a clip below the framebuffer is dropped", rect(10, 900, 5, 5).clip_to(frame));
    gone("a clip that only touches an edge is dropped", rect(1280, 10, 5, 5).clip_to(frame));
    gone("an empty clip is dropped", rect(10, 10, 0, 5).clip_to(frame));

    same(
        "two clips apart are shown as the rectangle around both",
        Some(rect(10, 10, 5, 5).merge(rect(100, 60, 5, 5))),
        rect(10, 10, 95, 55),
    );
    same(
        "a clip inside another leaves the outer one",
        Some(rect(0, 0, 50, 50).merge(rect(10, 10, 5, 5))),
        rect(0, 0, 50, 50),
    );
    same(
        "two clips side by side make one strip",
        Some(rect(10, 10, 5, 5).merge(rect(15, 10, 5, 5))),
        rect(10, 10, 10, 5),
    );

    // What the X server sends for a line of text drawn at the top of the
    // screen: many one-pixel clips, unioned and cut.
    let mut shown: Option<DamageRect> = None;
    for n in 0..20 {
        let clip = rect(200 + n * 8, 40, 8, 16).clip_to(frame);
        shown = Some(match (shown, clip) {
            (Some(a), Some(b)) => a.merge(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return test_fail("the clips of a text line", "every clip was dropped"),
        });
    }
    same("the clips of a text line are shown as one rectangle", shown, rect(200, 40, 160, 16));

    // The clips of one DIRTYFB call as the ioctl hands them over:
    // (x1, y1, x2, y2), the right and bottom edges exclusive. A call
    // without clips is a whole plane and does not come through here.
    let clip = |x1: u16, y1: u16, x2: u16, y2: u16| (x1, y1, x2, y2);
    same(
        "one clip inside the framebuffer is its own union",
        dirty_union(&[clip(10, 20, 40, 60)], false, frame),
        rect(10, 20, 30, 40),
    );
    same(
        "clips apart are shown as the rectangle around both",
        dirty_union(&[clip(10, 10, 15, 15), clip(100, 60, 105, 65)], false, frame),
        rect(10, 10, 95, 55),
    );
    same(
        "a clip over the edges is cut to the framebuffer",
        dirty_union(&[clip(1270, 790, 1300, 830)], false, frame),
        rect(1270, 790, 10, 10),
    );
    gone(
        "clips outside the framebuffer leave nothing to show",
        dirty_union(&[clip(1300, 10, 1305, 15), clip(10, 900, 15, 905)], false, frame),
    );
    // An annotated copy hands its rectangles in pairs; the reference
    // shows the first of each pair (drm_atomic_helper_dirtyfb reads
    // every second clip from the first), and without the annotation
    // every clip counts.
    let copy = [clip(0, 0, 10, 10), clip(500, 400, 510, 410), clip(0, 0, 10, 10), clip(600, 400, 610, 410)];
    same(
        "an annotated copy shows the first rectangle of each pair",
        dirty_union(&copy, true, frame),
        rect(0, 0, 10, 10),
    );
    same(
        "without the annotation every clip counts",
        dirty_union(&copy, false, frame),
        rect(0, 0, 610, 410),
    );
    gone(
        "an annotated copy whose rectangles lie outside shows nothing",
        dirty_union(&[clip(2000, 2000, 2010, 2010), clip(0, 0, 10, 10)], true, frame),
    );
}
