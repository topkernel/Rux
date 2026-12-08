//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Goldfish RTC driver — boot-time wall clock source of the QEMU `virt`
//! machine (riscv64). x86_64 reads the PC's CMOS RTC instead: the
//! `cmos` module at the end of this file.
//!
//! QEMU's `virt` machine instantiates a `goldfish-rtc` device at
//! 0x101000 unconditionally (hw/riscv/virt.c: `sysbus_create_simple
//! ("goldfish-rtc", ...)`; visible in the DTB as "google,goldfish-rtc").
//! No `-device` flag is needed. The device exposes the host wall clock
//! (as of VM start) plus guest uptime as a 64-bit nanosecond counter,
//! split across two 32-bit little-endian MMIO registers.
//!
//! Why not fw_cfg `FW_CFG_RTC_TIME` (selector 0x15): the entry does not
//! exist in QEMU v10.2.2 — `hw/nvram/fw_cfg.c`, `include/hw/nvram/
//! fw_cfg.h`, the standard-headers copy and `docs/specs/fw_cfg.rst`
//! contain no RTC entry at all, and the RISC-V `virt` machine's
//! `create_fw_cfg()` registers only `FW_CFG_NB_CPUS` (+ the common
//! set). Selecting an unregistered key yields a zero-length entry, so
//! every read returns 0 (verified empirically: the selector accepts
//! writes and the signature item reads "QEMU", but 0x15 reads as 0).
//! The goldfish RTC is the virt machine's RTC.
//!
//! Register map (32-bit LE, all accesses must be exactly 4 bytes):
//!   0x00 TIME_LOW    read: bits  0-31 of the ns counter
//!   0x04 TIME_HIGH   read: bits 32-63 of the ns counter
//!   0x08+ alarm/IRQ registers — unused here
//!
//! Model: REALTIME = monotonic (CLINT `time` CSR) + WALL_EPOCH_OFFSET_SECS
//! (syscall/time.rs). `rtc_init_wall_clock()` reads the device once at
//! boot and derives the offset; settimeofday/clock_settime re-derive it.
//!
//! Until 2026-12-08 x86_64 went through the goldfish path too. 0x101000
//! is ordinary memory on a PC, so the read gave a value below the
//! plausibility floor, the offset stayed 0, and the system clock began at
//! the epoch: an Ubuntu 24.04 guest ran 56 days behind its host (its
//! service manager had pinned the clock to the image's build date), and
//! no `/dev/rtc0` existed.
#![forbid(unsafe_code)]

/// MMIO base of the goldfish RTC on the QEMU virt platform.
pub const GOLDFISH_RTC_BASE: u64 = 0x101_000;

/// Kernel-half alias of the device page used for actual register reads.
/// The kernel VA the page was resolved to (still valid under every user
/// CR3); x86_64 no longer reads the device, see `cmos` below.
#[cfg(not(feature = "x86_64"))]
pub(crate) static GOLDFISH_RTC_VA: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0x101_000);

/// Size of the mapped device region (one page — the register file is
/// 0x20 bytes but the DTB reg spec is the full page).
pub const GOLDFISH_RTC_SIZE: u64 = 0x1000;

#[cfg(not(feature = "x86_64"))]
const REG_TIME_LOW: u64 = 0x00;
#[cfg(not(feature = "x86_64"))]
const REG_TIME_HIGH: u64 = 0x04;

/// Read the RTC's nanosecond counter (host wall clock at VM start + guest
/// uptime, in ns since the Unix epoch).
///
/// The counter is latched one 32-bit half at a time, so a naive
/// LOW/HIGH pair can tear across a low-word wrap (every ~4.3 s of ns).
/// The reference kernel's goldfish-rtc driver re-reads TIME_HIGH around
/// the LOW read and retries until it is stable — same protocol here.
#[cfg(not(feature = "x86_64"))]
pub fn read_ns() -> u64 {
    loop {
        let hi1 = crate::drivers::edges::rtc_read_reg(REG_TIME_HIGH) as u64;
        let lo = crate::drivers::edges::rtc_read_reg(REG_TIME_LOW) as u64;
        let hi2 = crate::drivers::edges::rtc_read_reg(REG_TIME_HIGH) as u64;
        if hi1 == hi2 {
            return (hi1 << 32) | lo;
        }
    }
}

/// Sanity floor for a plausible RTC reading in NANOseconds: 2001-09-09
/// (1e9 s = 1e18 ns) — filters out a zero/garbage read without rejecting
/// any realistic host date. (The device is read as ns, not s!)
#[cfg(not(feature = "x86_64"))]
const MIN_PLAUSIBLE_RTC_NS: u64 = 1_000_000_000_000_000_000;

/// Read the goldfish RTC once at boot and derive the wall-clock epoch
/// offset.
///
/// The offset is rounded to the nearest second so the composite
/// (monotonic + offset) REALTIME stays within half a second of the RTC
/// value; sub-second accuracy would need a fractional offset in the
/// model (vDSO data page carries whole seconds only).
///
/// Must run after `setup_device_mappings()` (device page mapped) and
/// before `vdso_init()` (which snapshots the offset into the vDSO data
/// page). If the device does not report a plausible time the offset
/// stays 0 and the system runs on monotonic boot time.
#[cfg(not(feature = "x86_64"))]
fn goldfish_init_wall_clock() {
    let rtc_ns = read_ns();
    if rtc_ns < MIN_PLAUSIBLE_RTC_NS {
        return;
    }

    // Monotonic clock in ns at (almost) the same instant: 10 MHz CLINT
    // `time` CSR = 100 ns per cycle exactly.
    let mono_ns = crate::arch::cpu::read_time().saturating_mul(100);

    // wall = mono + offset  ⇒  offset = rtc - mono (round to nearest).
    let offset_secs = rtc_ns.saturating_sub(mono_ns).saturating_add(500_000_000) / 1_000_000_000;
    crate::timer::set_wall_epoch_offset_secs(offset_secs);
}

/// Arm the wall clock from the platform's RTC. One boot-time read derives
/// the REALTIME epoch offset used by clock_gettime/gettimeofday, the vDSO
/// fast path and filesystem timestamps. Must precede `vdso_init()` (which
/// snapshots the offset) and any file creation. If the platform has no
/// readable RTC the offset stays 0 and the system runs on monotonic boot
/// time.
pub fn rtc_init_wall_clock() {
    #[cfg(feature = "x86_64")]
    cmos::init_wall_clock();

    #[cfg(not(feature = "x86_64"))]
    goldfish_init_wall_clock();
}

/// Current wall-clock seconds since the Unix epoch.
///
/// Single canonical timestamp source for filesystems (ext4 mtime/ctime,
/// tmpfs, rootfs) and UTIME_NOW: monotonic seconds + the wall offset.
/// Once the RTC has been read (or settimeofday ran) this is real UTC.
///
/// Coarse, tick-grid-snapped (see drivers/timer::coarse_ns_since_boot):
/// this MUST agree with what clock_gettime(CLOCK_REALTIME_COARSE)
/// returns — LTP utime01 brackets a utime(NULL) stamp between two
/// CLOCK_REALTIME_COARSE samples, and the old live-rdtime conversion
/// here ran ahead of the coarse reads whenever tick-handler updates
/// lagged the timebase.
pub fn wall_secs() -> u64 {
    (crate::drivers::timer::coarse_ns_since_boot()
        + crate::timer::wall_epoch_offset_ns())
        / 1_000_000_000
}

/// Tick-cached wall second for ADVISORY stamps only (oc-rc read-path
/// relatime gate): one relaxed load instead of a TSC read + divide per
/// read(2). Refreshed from `wall_secs()` by the timer tick; stale by at
/// most one tick. Never a substitute for `wall_secs()` where LTP
/// brackets a stamp against CLOCK_REALTIME_COARSE (utime/utimensat keep
/// the exact form). 0 before the first refresh — callers treat 0 as
/// "not cached yet" and fall back.
static CACHED_WALL_SECS: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// Per-tick refresh (timer ISR, idempotent, multi-CPU safe).
pub fn tick_refresh_cached_secs() {
    let s = wall_secs() as u32;
    CACHED_WALL_SECS.store(s, core::sync::atomic::Ordering::Relaxed);
}

/// Cached advisory wall second (0 = not yet refreshed).
#[inline]
pub fn cached_wall_secs() -> u32 {
    CACHED_WALL_SECS.load(core::sync::atomic::Ordering::Relaxed)
}

/// The PC's MC146818 RTC — the boot-time wall clock source of x86_64.
/// Mirrors `drivers/rtc/rtc-mc146818-lib.c`, `arch/x86/kernel/rtc.c`
/// and `drivers/rtc/lib.c` of the reference kernel.
///
/// The chip sits behind two I/O ports: 0x70 takes a register index, 0x71
/// carries its data byte. It keeps the time in registers 0–9 and rewrites
/// them once a second; while an update is in progress (up to 2 ms, shown
/// by status register A's UIP bit) the time registers read as garbage.
/// A reading is taken only while UIP is clear and is looked at again
/// after it was taken (`mc146818_avoid_uip`).
///
/// The reference sets the system clock from this chip in a late initcall
/// (`rtc_hctosys_init`, through the rtc0 device); this kernel's boot path
/// reads the chip directly (`init_wall_clock`) — same reading, same checks.
#[cfg(feature = "x86_64")]
pub(crate) mod cmos {
    use crate::sync::spinlock::Spinlock;

    // Register indices, in the reference's names.
    const RTC_SECONDS: u8 = 0x00;
    const RTC_MINUTES: u8 = 0x02;
    const RTC_HOURS: u8 = 0x04;
    const RTC_DAY_OF_MONTH: u8 = 0x07;
    const RTC_MONTH: u8 = 0x08;
    const RTC_YEAR: u8 = 0x09;
    /// Status register A.
    const RTC_FREQ_SELECT: u8 = 0x0a;
    /// Status register B.
    const RTC_CONTROL: u8 = 0x0b;

    /// Status register A, bit 7: an update cycle is in progress.
    const RTC_UIP: u8 = 0x80;
    /// Status register B, bit 2: the time registers hold binary, not BCD.
    const RTC_DM_BINARY: u8 = 0x04;

    const RTC_PORT_ADDR: u16 = 0x70;
    const RTC_PORT_DATA: u16 = 0x71;

    /// `UIP_RECHECK_DELAY`: the pause between two looks at UIP.
    const UIP_RECHECK_DELAY_US: u64 = 100;
    /// Nominal ticks in one such pause (100 ns per tick at 10 MHz).
    const UIP_RECHECK_DELAY_TICKS: u64 =
        crate::config::TIMER_CLOCK_FREQ_HZ / 1_000_000 * UIP_RECHECK_DELAY_US;

    /// `uip_recheck_loops_ms`: the milliseconds spent by `loops` such pauses.
    const fn uip_recheck_loops_ms(loops: u64) -> u64 {
        loops / (1000 / UIP_RECHECK_DELAY_US)
    }

    /// The reference's `rtc_lock`: one chip, one pair of index/data ports.
    static RTC_LOCK: Spinlock<()> = Spinlock::new(());

    /// `CMOS_READ` (the reference's `rtc_cmos_read`): the index goes to
    /// 0x70 with its top bit clear — that bit is the NMI mask — and the
    /// byte comes back from 0x71.
    fn cmos_read(addr: u8) -> u8 {
        crate::arch::x86_64::cpu::outb(RTC_PORT_ADDR, addr & 0x7f);
        crate::arch::x86_64::cpu::inb(RTC_PORT_DATA)
    }

    /// `udelay(UIP_RECHECK_DELAY_US)` on the nominal tick.
    fn udelay_recheck() {
        let start = crate::arch::cpu::read_time();
        while crate::arch::cpu::read_time().saturating_sub(start) < UIP_RECHECK_DELAY_TICKS {
            core::hint::spin_loop();
        }
    }

    /// Take a reading between two looks at UIP — the reference's
    /// `mc146818_avoid_UIP`. `read` may run more than once; `timeout_ms`
    /// bounds the wait. False when the chip showed no quiet moment in it.
    fn mc146818_avoid_uip(timeout_ms: u64, mut read: impl FnMut(u8)) -> bool {
        let mut loops: u64 = 0;
        while uip_recheck_loops_ms(loops) < timeout_ms {
            {
                let _lock = RTC_LOCK.lock_irqsave();

                // The second value is stored before UIP is checked so that
                // a long NMI landing after the check cannot make an update
                // cycle invisible. An update takes at most ~2 ms; poll for
                // its end.
                let seconds = cmos_read(RTC_SECONDS);

                if cmos_read(RTC_FREQ_SELECT) & RTC_UIP != 0 {
                    drop(_lock);
                    udelay_recheck();
                    loops += 1;
                    continue;
                }

                // Revalidate the readout above.
                if seconds != cmos_read(RTC_SECONDS) {
                    drop(_lock);
                    loops += 1;
                    continue;
                }

                read(seconds);

                // UIP again: set now, and the values just read may be
                // garbage.
                if cmos_read(RTC_FREQ_SELECT) & RTC_UIP != 0 {
                    drop(_lock);
                    udelay_recheck();
                    loops += 1;
                    continue;
                }

                // A NMI may have interrupted the sequence: a changed
                // seconds value says it took longer than UIP was clear.
                if seconds != cmos_read(RTC_SECONDS) {
                    drop(_lock);
                    loops += 1;
                    continue;
                }
            }

            if uip_recheck_loops_ms(loops) >= 100 {
                crate::pr_warn!(
                    "rtc: reading the current time from the CMOS RTC took around {} ms",
                    uip_recheck_loops_ms(loops)
                );
            }
            return true;
        }
        false
    }

    /// The time registers as read, one byte each (the reference's
    /// `mc146818_get_time_callback` leaves them in its parameter block).
    #[derive(Clone, Copy, Default)]
    pub(crate) struct RawTime {
        pub sec: u8,
        pub min: u8,
        pub hour: u8,
        pub mday: u8,
        pub mon: u8,
        pub year: u8,
        pub century: u8,
        /// Status register B.
        pub ctrl: u8,
    }

    /// Broken-down time with the reference's `struct rtc_time` field
    /// conventions: `tm_year` counts from 1900, `tm_mon` is 0–11.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct RtcTime {
        pub tm_year: i32,
        pub tm_mon: i32,
        pub tm_mday: i32,
        pub tm_hour: i32,
        pub tm_min: i32,
        pub tm_sec: i32,
    }

    /// Read the current time — the reference's `mc146818_get_time`. None
    /// when the chip did not settle within `timeout_ms` (`-ETIMEDOUT`).
    pub(crate) fn mc146818_get_time(timeout_ms: u64) -> Option<RtcTime> {
        // The century register, where the firmware says it is.
        let century_reg = crate::drivers::intc::apic::find_fadt_century();
        let mut raw = RawTime::default();
        if !mc146818_avoid_uip(timeout_ms, |seconds| {
            raw = RawTime {
                sec: seconds,
                min: cmos_read(RTC_MINUTES),
                hour: cmos_read(RTC_HOURS),
                mday: cmos_read(RTC_DAY_OF_MONTH),
                mon: cmos_read(RTC_MONTH),
                year: cmos_read(RTC_YEAR),
                century: century_reg.map(cmos_read).unwrap_or(0),
                ctrl: cmos_read(RTC_CONTROL),
            }
        }) {
            return None;
        }
        Some(decode_raw_time(&raw))
    }

    /// `bcd2bin`.
    pub(crate) const fn bcd2bin(val: u8) -> u8 {
        (val & 0x0f) + ((val >> 4) * 10)
    }

    /// The tail of the reference's `mc146818_get_time`: BCD unless status
    /// register B says binary, then the century register and the chip's
    /// two-digit year turned into `tm_year`.
    pub(crate) fn decode_raw_time(raw: &RawTime) -> RtcTime {
        let (mut sec, mut min, mut hour, mut mday, mut mon, mut year, mut century) = (
            raw.sec as i32,
            raw.min as i32,
            raw.hour as i32,
            raw.mday as i32,
            raw.mon as i32,
            raw.year as i32,
            raw.century as i32,
        );
        if raw.ctrl & RTC_DM_BINARY == 0 {
            sec = bcd2bin(raw.sec) as i32;
            min = bcd2bin(raw.min) as i32;
            hour = bcd2bin(raw.hour) as i32;
            mday = bcd2bin(raw.mday) as i32;
            mon = bcd2bin(raw.mon) as i32;
            year = bcd2bin(raw.year) as i32;
            century = bcd2bin(raw.century) as i32;
        }
        if century > 19 {
            year += (century - 19) * 100;
        }
        if year <= 69 {
            year += 100;
        }
        RtcTime {
            tm_sec: sec,
            tm_min: min,
            tm_hour: hour,
            tm_mday: mday,
            tm_mon: mon - 1,
            tm_year: year,
        }
    }

    /// `is_leap_year`: a year divisible by 4 but not by 100, or by 400.
    pub(crate) const fn is_leap_year(year: i32) -> bool {
        (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
    }

    /// `rtc_month_days`: `month` is 0–11.
    pub(crate) fn rtc_month_days(month: i32, year: i32) -> i32 {
        const RTC_DAYS_IN_MONTH: [i32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        match RTC_DAYS_IN_MONTH.get(month as usize) {
            Some(days) => days + (is_leap_year(year) && month == 1) as i32,
            None => 0,
        }
    }

    /// The reference's `rtc_valid_tm`: a time that can be turned into
    /// seconds — not before 1970, a real calendar date, each field in
    /// range.
    pub(crate) fn rtc_valid_tm(tm: &RtcTime) -> bool {
        tm.tm_year >= 70
            && tm.tm_year <= i32::MAX - 1900
            && (0..12).contains(&tm.tm_mon)
            && tm.tm_mday >= 1
            && tm.tm_mday <= rtc_month_days(tm.tm_mon, tm.tm_year + 1900)
            && (0..24).contains(&tm.tm_hour)
            && (0..60).contains(&tm.tm_min)
            && (0..60).contains(&tm.tm_sec)
    }

    /// The reference's `mktime64` (kernel/time/time.c), `mon0` 1–12.
    pub(crate) fn mktime64(
        year0: i64,
        mon0: i64,
        mday: i64,
        hour: i64,
        min: i64,
        sec: i64,
    ) -> i64 {
        let (mut mon, mut year) = (mon0 - 2, year0);

        /* 1..12 -> 11,12,1..10 */
        if mon <= 0 {
            mon += 12; /* Puts Feb last since it has leap day */
            year -= 1;
        }

        ((((year / 4 - year / 100 + year / 400 + 367 * mon / 12 + mday) + year * 365 - 719499)
            * 24
            + hour) /* hours — midnight tomorrow handled here */
            * 60
            + min) /* minutes */
            * 60
            + sec /* finally seconds */
    }

    /// The reference's `rtc_tm_to_time64`.
    pub(crate) fn rtc_tm_to_time64(tm: &RtcTime) -> i64 {
        mktime64(
            (tm.tm_year + 1900) as i64,
            (tm.tm_mon + 1) as i64,
            tm.tm_mday as i64,
            tm.tm_hour as i64,
            tm.tm_min as i64,
            tm.tm_sec as i64,
        )
    }

    /// Set the system clock from the chip — the reference's
    /// `rtc_hctosys_init`: read, check, then set the time to the whole
    /// second. A chip that cannot be read, or reports an invalid time,
    /// leaves the offset alone; the warning says so.
    pub(crate) fn init_wall_clock() {
        let Some(tm) = mc146818_get_time(1000) else {
            crate::pr_warn!(
                "rtc: unable to read the current time from the CMOS RTC — the system clock starts at the epoch"
            );
            return;
        };
        if !rtc_valid_tm(&tm) {
            crate::pr_warn!(
                "rtc: the CMOS RTC reports an invalid time (year {} month {} day {} {}:{}:{}) — the system clock starts at the epoch",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
            return;
        }
        let secs = rtc_tm_to_time64(&tm);

        // REALTIME = monotonic + offset, the offset in whole seconds
        // (timer.rs). Set from the monotonic seconds at this point, the
        // clock reads the chip's second plus whatever fraction of a
        // second has passed here: ahead of the chip by less than a second.
        let mono_secs = crate::arch::cpu::read_time() / crate::config::TIMER_CLOCK_FREQ_HZ;
        crate::timer::set_wall_epoch_offset_secs((secs as u64).saturating_sub(mono_secs));

        crate::pr_info!(
            "rtc: setting system clock to {}-{:02}-{:02} {:02}:{:02}:{:02} UTC ({} seconds since the epoch)",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            secs
        );
    }
}
