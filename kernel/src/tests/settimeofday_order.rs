//! Boot-time unit tests of the order in which a call that sets the
//! clock is checked.
//!
//! The reference answers the clock and the pointers of a call first,
//! then the time, and asks for CAP_SYS_TIME last: a caller without the
//! capability that passes a second before the epoch gets EINVAL, not
//! EPERM. LTP settimeofday02 drops the capability and asks for exactly
//! that; the libc of the image routes `settimeofday` through
//! `clock_settime`.

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::errno::constants::{EFAULT, EINVAL, EPERM};
use crate::sched;
use crate::security::{capable, Cap, CAP_SYS_TIME};
use crate::syscall::time::{
    settod_check, sys_clock_settime, sys_settimeofday, CLOCK_MONOTONIC, CLOCK_REALTIME,
    TIME_SETTOD_SEC_MAX,
};

const GROUP: &str = "settimeofday-order";

// Below every arch's user limit and mapped in no address space.
const UNMAPPED: u64 = 0x1_0000_0000;

pub fn test_settimeofday_order() {
    test_group_start(GROUP);

    let cur: *mut crate::process::task::Task = match sched::current() {
        Some(t) => t,
        None => {
            test_skip(GROUP, "no current task in test context");
            return;
        }
    };
    if !capable(CAP_SYS_TIME) {
        test_skip(GROUP, "test context lacks CAP_SYS_TIME");
        return;
    }
    // SAFETY: cur is a live task pointer; cred_mut is exclusive here.
    let saved = unsafe { (*cur).cred_mut().clone() };
    let drop_cap = || {
        // SAFETY: as above; the set is restored before the group ends.
        unsafe {
            let cred = (*cur).cred_mut();
            cred.cap_effective = cred.cap_effective.intersect(Cap::new(!(1u64 << CAP_SYS_TIME)));
        }
    };
    let restore = || {
        // SAFETY: as above.
        unsafe { *(*cur).cred_mut() = saved.clone() }
    };
    let expect = |name: &str, got: i64, want: i64| {
        if got == want {
            test_pass(name);
        } else {
            test_fail(name, &alloc::format!("answered {}", -got));
        }
    };

    // 1. Through the entries, without the capability: the clock and
    //    the pointers are answered before the capability is asked for.
    drop_cap();
    if capable(CAP_SYS_TIME) {
        test_skip(GROUP, "CAP_SYS_TIME could not be dropped");
        return;
    }
    expect(
        "clock_settime on a clock that cannot be set is EINVAL without CAP_SYS_TIME",
        sys_clock_settime([CLOCK_MONOTONIC as u64, UNMAPPED, 0, 0, 0, 0]),
        -(EINVAL as i64),
    );
    expect(
        "clock_settime with a NULL pointer is EFAULT without CAP_SYS_TIME",
        sys_clock_settime([CLOCK_REALTIME as u64, 0, 0, 0, 0, 0]),
        -(EFAULT as i64),
    );
    expect(
        "clock_settime with an unmapped pointer is EFAULT without CAP_SYS_TIME",
        sys_clock_settime([CLOCK_REALTIME as u64, UNMAPPED, 0, 0, 0, 0]),
        -(EFAULT as i64),
    );
    expect(
        "settimeofday with an unmapped time is EFAULT without CAP_SYS_TIME",
        sys_settimeofday([UNMAPPED, 0, 0, 0, 0, 0]),
        -(EFAULT as i64),
    );
    expect(
        "settimeofday with an unmapped zone is EFAULT without CAP_SYS_TIME",
        sys_settimeofday([0, UNMAPPED, 0, 0, 0, 0]),
        -(EFAULT as i64),
    );
    expect(
        "settimeofday of a zone alone is EPERM without CAP_SYS_TIME",
        sys_settimeofday([0, 0, 0, 0, 0, 0]),
        -(EPERM as i64),
    );
    restore();

    // 2. The check the entries make once they have read the time: the
    //    time is answered without the capability.
    for (sec, nsec, what) in [
        (-1i64, 0i64, "a second before the epoch"),
        (0, -1, "a nanosecond field below zero"),
        (0, 1_000_000_000, "a nanosecond field of one second"),
        (TIME_SETTOD_SEC_MAX, 0, "the last second beyond the range"),
        (i64::MAX, 0, "the largest second"),
    ] {
        drop_cap();
        expect(
            &alloc::format!("{what} is EINVAL without CAP_SYS_TIME"),
            settod_check(Some((sec, nsec)), None).err().map(|e| e as i64).unwrap_or(0),
            -(EINVAL as i64),
        );
    }
    // ... and the capability is asked of a time that is in range.
    drop_cap();
    expect(
        "a time in range is EPERM without CAP_SYS_TIME",
        settod_check(Some((100, 0)), None).err().map(|e| e as i64).unwrap_or(0),
        -(EPERM as i64),
    );
    expect(
        "a zone alone is EPERM without CAP_SYS_TIME",
        settod_check(None, Some(0)).err().map(|e| e as i64).unwrap_or(0),
        -(EPERM as i64),
    );
    expect(
        "a call with nothing to set is EPERM without CAP_SYS_TIME",
        settod_check(None, None).err().map(|e| e as i64).unwrap_or(0),
        -(EPERM as i64),
    );
    restore();

    // 3. With the capability: the zone's range is answered, and the
    //    ends of the range of the time are in range. Nothing is set
    //    here: the check alone is called.
    for (minuteswest, what) in [(901i32, "a zone more than fifteen hours west"), (-901, "a zone more than fifteen hours east")] {
        expect(
            &alloc::format!("{what} is EINVAL with CAP_SYS_TIME"),
            settod_check(None, Some(minuteswest)).err().map(|e| e as i64).unwrap_or(0),
            -(EINVAL as i64),
        );
    }
    for (tv, zone, what) in [
        (None, 900, "a zone of fifteen hours west"),
        (None, -900, "a zone of fifteen hours east"),
        (Some((0, 0)), 0, "the epoch"),
        (Some((TIME_SETTOD_SEC_MAX - 1, 999_999_999)), 0, "the last second of the range"),
    ] {
        expect(
            &alloc::format!("{what} passes the check with CAP_SYS_TIME"),
            settod_check(tv, Some(zone)).err().map(|e| e as i64).unwrap_or(0),
            0,
        );
    }
    expect(
        "the last second of the range with a nanosecond field of one second is EINVAL",
        settod_check(Some((TIME_SETTOD_SEC_MAX - 1, 1_000_000_000)), None)
            .err()
            .map(|e| e as i64)
            .unwrap_or(0),
        -(EINVAL as i64),
    );

    restore();
    if capable(CAP_SYS_TIME) {
        test_pass("credentials restored after the settimeofday rows");
    } else {
        test_fail("credentials restored after the settimeofday rows", "CAP_SYS_TIME is still dropped");
    }
}
