//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! evdev character device interface
//!
//! Provides compatible /dev/input/eventX device
//!
//! Linux-parity checklist (xf86-input-evdev / libevdev / evtest probe path):
//! - EVIOCGVERSION / EVIOCGID / EVIOCGNAME(len) / EVIOCGPROP(len)
//! - EVIOCGBIT(ev, len) from the virtio device's own capability bitmaps
//! - EVIOCGABS(abs) from the virtio device's ABS_INFO config
//! - EVIOCGRAB (exclusive access) / EVIOCGKEY / EVIOCGLED / EVIOCGSW
//! - blocking read (sleep until an event arrives) and poll reporting POLLIN
//! - 24-byte input_event passthrough including EV_SYN/SYN_REPORT packets
//! - one event queue per open file description (the reference's struct
//!   evdev_client): every reader of a node sees every event, complete
//!   packets are what a read returns and a poll reports, and a reader
//!   that falls behind finds SYN_DROPPED
#![forbid(unsafe_code)]

use super::event::*;
use alloc::collections::vec_deque::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use crate::sync::spinlock::Spinlock;
use crate::fs::file::{File, FileOps};
use crate::fs::dev_t::{DevNo, DEV_EVDEV_KEYBOARD, DEV_EVDEV_POINTER};
use crate::fs::devfs;

// ============================================================================
// evdev ioctl command decoding
// ============================================================================

/// ioctl NR (command byte) base values from <uapi/linux/input.h>. The size
/// field of EVIOCGNAME/EVIOCGBIT-style commands carries the user buffer
/// length and must be honored, so commands are decoded by NR + DIR instead
/// of compared as whole u32s.
const NR_VERSION: u32 = 0x01; // EVIOCGVERSION
const NR_ID: u32 = 0x02; // EVIOCGID
const NR_REP_GET: u32 = 0x03; // EVIOCGREP
const NR_REP_SET: u32 = 0x04; // EVIOCSREP
const NR_NAME: u32 = 0x06; // EVIOCGNAME(len)
const NR_PHYS: u32 = 0x07; // EVIOCGPHYS(len)
const NR_UNIQ: u32 = 0x08; // EVIOCGUNIQ(len)
const NR_PROP: u32 = 0x09; // EVIOCGPROP(len)
const NR_KEY_STATE: u32 = 0x18; // EVIOCGKEY(len)
const NR_LED_STATE: u32 = 0x19; // EVIOCGLED(len)
const NR_SND_STATE: u32 = 0x1a; // EVIOCGSND(len)
const NR_SW_STATE: u32 = 0x1b; // EVIOCGSW(len)
const NR_BIT_BASE: u32 = 0x20; // EVIOCGBIT(ev, len): 0x20 + ev
const NR_ABS_BASE: u32 = 0x40; // EVIOCGABS(abs): 0x40 + abs
const NR_GRAB: u32 = 0x90; // EVIOCGRAB
const NR_SCLOCKID: u32 = 0xa0; // EVIOCSCLOCKID

/// ABS_MAX: the highest axis an absinfo request can name (ABS_CNT is
/// one past it).
const ABS_MAX: u32 = 0x3f;

const IOC_READ: u32 = 2; // _IOC_WRITE/_IOC_READ from asm-generic/ioctl.h
const IOC_WRITE: u32 = 1;

#[inline]
fn ioc_nr(cmd: u32) -> u32 {
    cmd & 0xff
}

#[inline]
fn ioc_size(cmd: u32) -> usize {
    ((cmd >> 16) & 0x3fff) as usize
}

#[inline]
fn ioc_dir(cmd: u32) -> u32 {
    cmd >> 30
}

/// The axis an EVIOCGABS(abs) request names, or None for any other
/// request: the reference's `(_IOC_NR(cmd) & ~ABS_MAX) == _IOC_NR(EVIOCGABS(0))`
/// under the read direction (drivers/input/evdev.c). Until 2026-12-08
/// the dispatch took axes 0..7 only, so the multitouch axes of the
/// touchscreen (ABS_MT_POSITION_X/Y, 0x35 and 0x36) answered ENOTTY;
/// libevdev reads the absinfo of every axis the device declares and
/// gives the device up on the first failure, and the input service of
/// the OH image closed the touchscreen's event node again.
pub(crate) fn eviocgabs_axis(cmd: u32) -> Option<u32> {
    let nr = ioc_nr(cmd);
    if ioc_dir(cmd) == IOC_READ && (NR_ABS_BASE..=NR_ABS_BASE + ABS_MAX).contains(&nr) {
        Some(nr - NR_ABS_BASE)
    } else {
        None
    }
}

// ============================================================================
// Input device ID structure
// ============================================================================

/// Input device ID (input_id)
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct InputId {
    /// Bus type
    pub bustype: u16,
    /// Vendor ID
    pub vendor: u16,
    /// Product ID
    pub product: u16,
    /// Version
    pub version: u16,
}

/// input_absinfo (uapi layout): current value + the five virtio_absinfo
/// fields.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InputAbsinfo {
    pub value: i32,
    pub minimum: i32,
    pub maximum: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub resolution: i32,
}

// ============================================================================
// Capability bitmaps
// ============================================================================

/// KEY_CNT = 768 bits = 96 bytes; uniform storage for every event type's
/// code bitmap (SYN/REL/ABS use far less).
const BITS_LEN: usize = 96;
/// Number of event types we carry code bitmaps for: EV_SYN..EV_ABS.
const BIT_TYPES: usize = 4;

/// INPUT_PROP_DIRECT (bit 1 of the property bitmap): the device is a
/// direct-input device, i.e. a touchscreen. The property bitmap is
/// INPUT_PROP_CNT = 32 bits; INPUT_PROP_MAX is 0x1f. Bit 0 is
/// INPUT_PROP_POINTER, a device that needs a pointer: until 2026-12-08
/// this constant was `1 << 0`, so the touchscreen node declared itself
/// an indirect pointer device and the input_id classification tagged it
/// as a mouse (or as nothing), never as a touchscreen.
pub const INPUT_PROP_DIRECT: u32 = 1 << 0x01;

/// Fill `out` with the derived "supported event types" bitmap (what Linux
/// reports for EVIOCGBIT(0, len)): a type is supported when its code bitmap
/// is non-empty; EV_SYN is always present (input core guarantees it).
fn evtype_bitmap(bits: &[[u8; BITS_LEN]; BIT_TYPES]) -> [u8; BITS_LEN] {
    let mut out = [0u8; BITS_LEN];
    out[0] |= 1 << (EV_SYN & 7); // bit 0
    if bits[1].iter().any(|&b| b != 0) {
        out[0] |= 1 << (EV_KEY & 7); // bit 1
    }
    if bits[2].iter().any(|&b| b != 0) {
        out[0] |= 1 << (EV_REL & 7); // bit 2
    }
    if bits[3].iter().any(|&b| b != 0) {
        out[0] |= 1 << (EV_ABS & 7); // bit 3
    }
    out
}

// ============================================================================
// evdev device
// ============================================================================

/// evdev event queue maximum capacity - from config
pub(crate) const EVENT_QUEUE_SIZE: usize = crate::config::EVDEV_EVENT_QUEUE_SIZE;

/// evdev device structure
pub struct EvdevDevice {
    /// Device name
    pub name: [u8; 32],
    /// The open file descriptions on this device. Every event is queued
    /// once for each of them — the reference keeps a struct evdev_client
    /// per open file — and epoll notification targets a FILE
    /// (File.file_id — a per-open generation counter, NOT the device
    /// number): an epoll-based reader is only re-armed when the
    /// notification carries ITS file id.
    ///
    /// Until 2026-12-09 the device had ONE queue and a four-slot table of
    /// file ids. The first reader took an event and no other open file
    /// saw it: systemd-logind, which opens every device carrying the
    /// power keys to watch for power presses (virtio-keyboard carries
    /// all keys), took every key event of the display manager's X server
    /// and its keyboard was dead while the pointer, on a node logind does
    /// not open, worked.
    clients: Spinlock<Vec<Arc<EvdevClient>>>,
    /// Events pushed since boot (rux:inputtrace (retired dfx=inputtrace) counter).
    pub events_pushed: core::sync::atomic::AtomicU32,
    /// Device ID
    pub id: InputId,
    /// Whether it is a pointer device
    pub is_pointer: bool,
    /// Code bitmaps for EV_SYN(0)/EV_KEY(1)/EV_REL(2)/EV_ABS(3), read from
    /// the virtio device config (VIRTIO_INPUT_CFG_EV_BITS) at init.
    ev_bits: [[u8; BITS_LEN]; BIT_TYPES],
    /// Input property bitmap (input_dev::propbit, INPUT_PROP_CNT bits):
    /// served by EVIOCGPROP and printed into the uevent's PROP= line.
    /// Set by the driver that builds the device (the touchscreen sets
    /// INPUT_PROP_DIRECT).
    prop_bits: u32,
    /// ABS axis info (min/max/fuzz/flat/res from VIRTIO_INPUT_CFG_ABS_INFO)
    /// — reported through EVIOCGABS. Slots: 0=ABS_X, 1=ABS_Y,
    /// 2=ABS_MT_POSITION_X(0x35), 3=ABS_MT_POSITION_Y(0x36). A device that
    /// ADVERTISES an MT axis must also answer a real range for it —
    /// libinput rejects whole devices whose MT axes report minimum==
    /// maximum (the silent device-drop face: probed, never read).
    absinfo: [InputAbsinfo; 4],
    /// EVIOCGRAB state (device-level; we have a single client in practice).
    grabbed: AtomicBool,
    /// LED state bitmap (bit N = LED_N), maintained from EV_LED writes the
    /// way Linux's evdev_write → input_inject_event does; readable back via
    /// EVIOCGLED(len).
    led_state: AtomicU32,
    /// Poll/select waiters (P3: event-driven poll). Woken when a packet is
    /// queued, so a waiter blocked in poll() on this device sleeps until
    /// a real input event arrives instead of waking at tick rate to
    /// re-check.
    pub poll_waitq: crate::process::wait::WaitQueueHead,
}

impl EvdevDevice {
    /// Create new evdev device
    pub fn new(name: &[u8], is_pointer: bool) -> Self {
        let mut name_arr = [0u8; 32];
        let len = name.len().min(31);
        name_arr[..len].copy_from_slice(&name[..len]);

        Self {
            name: name_arr,
            clients: Spinlock::new(Vec::new()),
            events_pushed: core::sync::atomic::AtomicU32::new(0),
            id: InputId {
                bustype: 0x0019, // BUS_VIRTIO
                vendor: 0x1AF4,  // Red Hat
                product: if is_pointer { 0x1052 } else { 0x1052 },
                version: 0x0001,
            },
            is_pointer,
            ev_bits: [[0u8; BITS_LEN]; BIT_TYPES],
            prop_bits: 0,
            absinfo: [InputAbsinfo::default(); 4],
            grabbed: AtomicBool::new(false),
            led_state: AtomicU32::new(0),
            poll_waitq: crate::process::wait::WaitQueueHead::new(),
        }
    }

    /// Install a capability bitmap for event type `ev` (0..=3).
    pub fn set_ev_bits(&mut self, ev: usize, bits: &[u8; BITS_LEN]) {
        if ev < BIT_TYPES {
            self.ev_bits[ev] = *bits;
        }
    }

    /// Set the input property bitmap (input_dev::propbit).
    pub fn set_prop_bits(&mut self, props: u32) {
        self.prop_bits = props;
    }

    /// The input property bitmap, as bytes for EVIOCGPROP (bit N in byte
    /// N / 8, INPUT_PROP_CNT bits).
    fn prop_bytes(&self) -> [u8; 4] {
        self.prop_bits.to_ne_bytes()
    }

    /// Install ABS axis info. `axis` is the evdev ABS code: ABS_X(0),
    /// ABS_Y(1) map to slots 0/1; ABS_MT_POSITION_X(0x35)/Y(0x36) map to
    /// 2/3. Any other axis is ignored (no slot for it).
    pub fn set_absinfo(&mut self, axis: usize, min: i32, max: i32, fuzz: i32, flat: i32, res: i32) {
        let slot = match axis {
            0 => 0,
            1 => 1,
            0x35 => 2,
            0x36 => 3,
            _ => return,
        };
        self.absinfo[slot] = InputAbsinfo {
            value: 0,
            minimum: min,
            maximum: max,
            fuzz,
            flat,
            resolution: res,
        };
    }

    /// The absinfo record an EVIOCGABS(axis) request reads: the record
    /// installed for that axis, zeros for an axis without one (the
    /// reference returns the zeroed entry of its absinfo array), or
    /// None for a device without absolute axes (the reference's
    /// `!dev->absinfo`, EINVAL).
    pub fn absinfo_of(&self, axis: u32) -> Option<InputAbsinfo> {
        if !self.has_event_type(EV_ABS) {
            return None;
        }
        let slot = match axis {
            0 => 0,
            1 => 1,
            0x35 => 2,
            0x36 => 3,
            _ => return Some(InputAbsinfo::default()),
        };
        Some(self.absinfo[slot])
    }

    /// Whether the device carries a code bitmap for the event type.
    fn has_event_type(&self, ev: u16) -> bool {
        if ev == EV_SYN {
            return true;
        }
        let idx = ev as usize;
        idx < BIT_TYPES && self.ev_bits[idx].iter().any(|&b| b != 0)
    }

    /// Register a freshly opened file description: from now on it takes a
    /// copy of every event.
    pub fn attach_client(&self, client: Arc<EvdevClient>) {
        self.clients.lock_irqsave().push(client);
    }

    /// Forget a file description that is closing (its epoll watchers are
    /// gone with it).
    pub fn detach_client(&self, file_id: u64) {
        self.clients.lock_irqsave().retain(|c| c.file_id != file_id);
    }

    /// Push event (called from softirq context): one copy for every open
    /// file description (the reference's evdev_events), then the wake-ups.
    /// Only a complete packet wakes: it is what a read returns and a poll
    /// reports (the reference's evdev_pass_values wakes on SYN_REPORT).
    pub fn push_event(&self, event: InputEvent) {
        let complete_packet = event.type_ == EV_SYN && event.code == SYN_REPORT;
        {
            // The registry lock covers both loops: a file closing on
            // another CPU takes the same lock to leave the registry, so
            // every description queued to here is alive for the call.
            let clients = self.clients.lock_irqsave();
            for c in clients.iter() {
                c.pass_event(event);
            }
            if complete_packet {
                // …and wake the EPOLL waiters: an epoll-based reader (OH's
                // multimodalinput reads /dev/input/eventN through epoll)
                // that is blocked in epoll_wait() is parked on the EPOLL
                // wait queue, not on this device's poll queue — the device
                // wake below never reaches it. Without this notification
                // the event sits in the queue and the UI never sees the
                // gesture (the launcher swipe stays dead while the screen
                // renders fine).
                for c in clients.iter() {
                    crate::fs::event_notify::epoll_notify_file(c.file_id);
                }
            }
        }
        if !complete_packet {
            return;
        }
        // Wake poll/select waiters with no spinlock held (INV-LOCK-6
        // discipline: never nest a wait-queue wake inside a held spinlock).
        // input:evdev_wake (wake-drop hunt): when armed, wrap the wake with
        // a per-entry verdict — pre/post entry snapshots around
        // wake_up_all() split EMPTY / DELIVERED / REFUSED / STICKY / GONE
        // for every parked poller, with the GRQ linkage snapshot after.
        // Off by default like every tracepoint; the serial echo rides the
        // same armed() gate with the read-echo budget discipline.
        if crate::trace::EVENT_EVDEV_WAKE.armed() {
            self.wake_pollq_probed();
        } else {
            self.poll_waitq.wake_up_all();
        }
    }

    /// input:evdev_wake probe: wake the poll wait queue with a per-entry
    /// verdict (the wake-drop hunt's per-wake answer). Runs only when the
    /// tracepoint is armed; the serial echo carries the same verdicts so
    /// the OH rig (no in-guest tracefs) reads them off serial.
    ///
    /// Verdicts per pre-wake entry:
    ///   0 EMPTY     — queue had no entries at push time
    ///   1 DELIVERED — wake consumed the token AND the target left the
    ///                 sleeping state (linked for a pick, or already
    ///                 running through its poll re-scan)
    ///   2 REFUSED   — token returned (wake_up_process refused: the W1
    ///                 path — the entry stays eligible for the next push)
    ///   3 STICKY    — pre-woken token on a still-sleeping target at post
    ///                 time (the sc100 re-issue attempted this push)
    ///   4 GONE      — entry vanished inside the window (the sleeper's
    ///                 unwait raced the push — its own re-check owns the
    ///                 event)
    ///   5 RERAN     — token consumed and the target is parked AGAIN at
    ///                 post time: the wake ran it through the poll loop
    ///                 within the window (fast SMP round trip)
    fn wake_pollq_probed(&self) {
        use core::sync::atomic::{AtomicU64, Ordering};
        let (pre_waiters, pre) = self.poll_waitq.debug_entries_ptr();
        if pre.is_empty() {
            crate::trace::trace_evdev_wake(0, 0, 0, 0, 2, pre_waiters as u32);
            static EMPTY_N: AtomicU64 = AtomicU64::new(0);
            let n = EMPTY_N.fetch_add(1, Ordering::Relaxed);
            if input_echo_budget(n) {
                let q = self.clients.lock_irqsave().len();
                let mut l = HuntLine::new();
                l.push(b"INWK[");
                l.u64(n);
                l.push(b"]E ");
                for &c in self.name.iter().take_while(|&&c| c != 0).take(10) {
                    l.push(&[c]);
                }
                l.push(b" q=");
                l.u64(q as u64);
                // w= names the waiters COUNTER (not just list emptiness):
                // w>0 with an empty list is the counter/list divergence
                // signature; w=0 confirms nobody is registered at all.
                l.push(b" w=");
                l.u64(pre_waiters as u64);
                // (stE= row removed with the R127 eviction path: the
                // staleness screen is an invariant check now, there is
                // no eviction total.)
                l.push(b"\n");
                l.flush();
            }
            return;
        }
        self.poll_waitq.wake_up_all();
        let (post_waiters, post) = self.poll_waitq.debug_entries_ptr();
        static WK_ECHO_N: AtomicU64 = AtomicU64::new(0);
        for (pid, pre_state, pre_woken, task) in pre.iter() {
            if *pid == 0 {
                continue;
            }
            let post_e = post.iter().find(|(p, _, _, _)| p == pid);
            let (verdict, post_state) = match post_e {
                None => (4u32, 0u32),
                Some((_, st, woken, _)) => {
                    let st = *st;
                    let sleeping = st & 0x3 != 0; // INTERRUPTIBLE|UNINTERRUPTIBLE bits
                    if !*pre_woken {
                        if !*woken {
                            (2, st) // token returned — refused
                        } else if sleeping {
                            (5, st) // delivered, ran, re-parked inside window
                        } else {
                            (1, st) // delivered
                        }
                    } else if sleeping {
                        (3, st) // sticky token on sleeping target
                    } else {
                        (1, st) // re-issue delivered
                    }
                }
            };
            let linked = match crate::sched::sched::grq_diag_cfs_linked(*task) {
                Some(true) => 1,
                Some(false) => 0,
                None => 2,
            };
            crate::trace::trace_evdev_wake(
                *pid, verdict, *pre_state, post_state, linked, post_waiters as u32,
            );
            let n = WK_ECHO_N.fetch_add(1, Ordering::Relaxed);
            if input_echo_budget(n) {
                let mut l = HuntLine::new();
                l.push(b"INWK[");
                l.u64(n);
                l.push(b"] pid=");
                l.u64(*pid as u64);
                l.push(b" v=");
                l.u64(verdict as u64);
                l.push(b" pre=");
                l.u64(*pre_state as u64);
                l.push(b" post=");
                l.u64(post_state as u64);
                l.push(b" lnk=");
                l.u64(linked as u64);
                l.push(b" w=");
                l.u64(post_waiters as u64);
                l.push(b"\n");
                l.flush();
            }
        }
    }

}

/// One open file description of an evdev node (the reference's struct
/// evdev_client): the node it was opened on, the file's identity, and
/// this file's own copy of the events. Stored in File.private_data as a
/// Box, and in the device's registry as an Arc.
pub struct EvdevClient {
    /// The node: which EvdevDevice the file reads.
    pub devno: DevNo,
    /// File.file_id — what the epoll notification registry is keyed by.
    file_id: u64,
    queue: Spinlock<ClientQueue>,
}

/// One file's events: the reference's ring buffer with its head, tail
/// and packet_head.
struct ClientQueue {
    buffer: VecDeque<InputEvent>,
    /// How many leading entries of `buffer` end complete packets. A read
    /// and a poll see events up to here only.
    complete: usize,
}

/// SYN_DROPPED (uapi/linux/input.h).
pub(crate) const SYN_DROPPED: u16 = 0x03;

impl EvdevClient {
    pub fn new(devno: DevNo, file_id: u64) -> Self {
        Self {
            devno,
            file_id,
            queue: Spinlock::new(ClientQueue {
                buffer: VecDeque::with_capacity(EVENT_QUEUE_SIZE),
                complete: 0,
            }),
        }
    }

    /// Queue one event for this file (the reference's evdev_pass_values
    /// and __pass_event).
    fn pass_event(&self, event: InputEvent) {
        let syn_report = event.type_ == EV_SYN && event.code == SYN_REPORT;
        let mut q = self.queue.lock_irqsave();
        // An empty packet is not queued.
        if syn_report && q.complete == q.buffer.len() {
            return;
        }
        // The reference's ring keeps bufsize - 1 events: its head meets
        // its tail in the last slot.
        if q.buffer.len() >= EVENT_QUEUE_SIZE - 1 {
            // Full: every event not yet read is dropped, and the queue
            // holds SYN_DROPPED and the newest event. SYN_DROPPED is not
            // readable before the packet it opened is complete.
            let dropped = InputEvent {
                type_: EV_SYN,
                code: SYN_DROPPED,
                value: 0,
                ..event
            };
            q.buffer.clear();
            q.buffer.push_back(dropped);
            q.complete = 0;
        }
        q.buffer.push_back(event);
        if syn_report {
            q.complete = q.buffer.len();
        }
    }

    /// Take the next event of a complete packet (evdev_fetch_next_event).
    pub fn take_event(&self) -> Option<InputEvent> {
        let mut q = self.queue.lock_irqsave();
        if q.complete == 0 {
            return None;
        }
        let ev = q.buffer.pop_front();
        if ev.is_some() {
            q.complete -= 1;
        }
        ev
    }

    /// Events of complete packets still waiting in this file's queue.
    pub fn complete_events(&self) -> usize {
        self.queue.lock_irqsave().complete
    }

    /// Whether a complete packet waits — what a poll and a non-blocking
    /// read report.
    pub fn has_packet(&self) -> bool {
        self.queue.lock_irqsave().complete > 0
    }
}
// ============================================================================
// Global evdev devices
// ============================================================================

/// Keyboard evdev device (round-5: the OnceSlot owns the init-once
/// publication the hand-rolled static mut carried).
pub static EVDEV_KEYBOARD: crate::safety::slot::OnceSlot<EvdevDevice> =
    crate::safety::slot::OnceSlot::new();

/// Pointer evdev device
pub static EVDEV_POINTER: crate::safety::slot::OnceSlot<EvdevDevice> =
    crate::safety::slot::OnceSlot::new();

/// Touchscreen evdev device (event2): mirrors pointer coordinates with
/// touch protocol for OH multimodalinput.
pub static EVDEV_TOUCHSCREEN: crate::safety::slot::OnceSlot<EvdevDevice> =
    crate::safety::slot::OnceSlot::new();

// Registry accessors (INV-SREF-1 shape, unsafe-slim round 3): the
// three device slots are written ONCE by init_evdev (single-threaded
// boot) and never cleared; every EvdevDevice field readers/writers
// touch is an atomic or Spinlock-guarded, so shared/mutable views
// handed out here are sound post-init. These are the ONLY audited
// edges — call sites carry no unsafe.

pub fn evdev_keyboard() -> Option<&'static EvdevDevice> {
    EVDEV_KEYBOARD.get()
}
pub fn evdev_pointer() -> Option<&'static EvdevDevice> {
    EVDEV_POINTER.get()
}
pub fn evdev_touchscreen() -> Option<&'static EvdevDevice> {
    EVDEV_TOUCHSCREEN.get()
}


/// Whether a file id belongs to one of the three open evdev file
/// descriptions (the epoll_ctl probe uses this to filter).
pub fn file_id_is_input(fid: u64) -> bool {
    [evdev_keyboard(), evdev_pointer(), evdev_touchscreen()]
        .iter()
        .flatten()
        .any(|d| d.clients.lock_irqsave().iter().any(|c| c.file_id == fid))
}

/// Pids that opened an evdev node this boot (wake-drop hunt, max 8):
/// the PPARK/PRET echoes filter on this set so the input openers' poll
/// rounds are all visible without flooding the console with every
/// GLib main-loop park on the machine.
static EVDEV_OPENER_PIDS: [core::sync::atomic::AtomicU32; 8] =
    [const { core::sync::atomic::AtomicU32::new(0) }; 8];

fn latch_opener_pid(pid: u32) {
    for slot in EVDEV_OPENER_PIDS.iter() {
        match slot.compare_exchange(
            0,
            pid,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(v) if v == pid => return,
            Err(_) => continue,
        }
    }
}

/// True when `pid` opened an evdev node this boot (hunt filter).
pub fn evdev_opener_pid(pid: u32) -> bool {
    EVDEV_OPENER_PIDS
        .iter()
        .any(|s| s.load(Ordering::Acquire) == pid)
}

/// Resolve an EvdevDevice by its devfs device number (the devfs open
/// path uses this to stamp the device with the new file description).
pub fn device_of_devno(devno: DevNo) -> Option<&'static EvdevDevice> {
    if devno == DEV_EVDEV_KEYBOARD {
        evdev_keyboard()
    } else if devno == DEV_EVDEV_POINTER {
        evdev_pointer()
    } else if devno == crate::fs::dev_t::DEV_EVDEV_TOUCHSCREEN {
        evdev_touchscreen()
    } else {
        None
    }
}

/// The open file description behind an evdev file: the client that
/// evdev_open made. None for a file that is not an evdev file.
// EVDEV_* are initialized by init_evdev() before any file operations can
// occur; private_data holds the Box<Arc<EvdevClient>> made at open for as
// long as the file lives (the one audited deref is below).
fn client_of_file(file: &File) -> Option<&'static EvdevClient> {
    let ptr = file.private_data_ptr()?;
    // The Box<Arc<EvdevClient>> is file-lifetime; the audited INV-DRV-RAW
    // edge lends the Arc for the borrow's scope.
    Some(crate::drivers::edges::raw_ref(ptr as *const Arc<EvdevClient>).as_ref())
}

/// Make the client of a freshly opened evdev file (the reference's
/// evdev_open): it joins the device's registry and takes a copy of every
/// event from now on.
pub fn open_client(file: &File, devno: DevNo) {
    let client = Arc::new(EvdevClient::new(devno, file.file_id));
    if let Some(dev) = device_of_devno(devno) {
        dev.attach_client(client.clone());
        trace_open(dev, file, devno.minor);
    }
    // SAFETY-free: the Box goes into the file's private_data slot; the
    // audited INV-DRV-BOX edge takes it back at close.
    file.set_private_data(Box::into_raw(Box::new(client)) as *mut u8);
}

/// Resolve the EvdevDevice a file was opened against. Returns None for
/// non-evdev files (caller falls through to other ioctl handlers).
fn device_of_file(file: &File) -> Option<&'static EvdevDevice> {
    device_of_devno(client_of_file(file)?.devno)
}


// ============================================================================
// FileOps implementation
// ============================================================================

/// Interruptible timed sleep (milliseconds) used by the blocking read —
/// the task actually sleeps (yields the CPU) instead of busy-polling and
/// wakes early on signals.
///
/// Returns false if no task context / timer was available (caller should
/// fall back to a yield-style retry).
fn sleep_ms_interruptible(ms: u64) -> bool {
    use crate::process::task::{Task, TaskState};

    let target =
        crate::drivers::timer::get_jiffies() + crate::drivers::timer::msecs_to_jiffies(ms);

    let current = match crate::sched::current() {
        Some(c) => c,
        None => return false,
    };
    // current() is the safe handle to the running task (we are it).
    let pid = current.pid();

    // The input tasklet BH (IRQ-driven delivery) takes the INPUT_* locks
    // with IRQs disabled, so every task-context taker must too — a plain
    // holder interrupted by the device IRQ would deadlock against the BH
    // at irq_exit on this CPU. Registration failure means we must NOT
    // sleep.
    let timer_id = crate::timer::add_timer_wakeup(target, pid);
    if timer_id == 0 {
        return false;
    }

    loop {
        let jiffies_now = crate::drivers::timer::get_jiffies();
        if jiffies_now >= target || crate::signal::signal_pending() {
            crate::timer::del_timer(timer_id);
            return true;
        }

        // Mark INTERRUPTIBLE BEFORE the final re-check (state-first lost-
        // wakeup discipline, same as sys_nanosleep).
        current.set_state(TaskState::new(TaskState::INTERRUPTIBLE));
        let jiffies_now = crate::drivers::timer::get_jiffies();
        if jiffies_now >= target || crate::signal::signal_pending() {
            current.set_state(TaskState::new(TaskState::RUNNING));
            // A racing wake may have enqueued us while still executing —
            // take ourselves back off (NEW-C2 discipline).
            crate::sched::dequeue_task(current);
            crate::timer::del_timer(timer_id);
            return true;
        }

        // Syscall context runs with SIE=0 — re-arm so the timer tick can
        // reach this CPU and wake us.
        crate::arch::cpu::restore_irq(true);
        crate::sched::schedule();
        // Woke up (timer expiry or signal): loop tail re-checks and exits.
    }
}

/// Resolve the EvdevDevice AND its devfs minor a file was opened
/// against (the minor is the input:evdev_read/evdev_open `node` field).
// Same contract as device_of_file.
fn node_of_file(file: &File) -> Option<(&'static EvdevDevice, u32)> {
    let client = client_of_file(file)?;
    let devno = client.devno;
    device_of_devno(devno).map(|d| (d, devno.minor))
}

/// evdev read function (the reference's evdev_read)
///
/// The read takes events from THIS file's own queue — every open file
/// description of a node has one — and only whole packets: it returns as
/// many complete events as fit in the buffer. A blocking fd sleeps until
/// a packet is there, O_NONBLOCK answers -EAGAIN when none is. A buffer
/// too small for one event is -EINVAL; a zero-length one returns 0.
///
/// Until 2026-12-09 the read returned exactly one event, from a queue the
/// whole device shared: with two readers of a node the first one took each
/// event and the other never saw it. On Ubuntu 24.04 systemd-logind, which
/// reads every device carrying the power keys to watch for power presses,
/// took every key event of the display manager's X server.
///
/// The IRQ-driven tasklet BH pushes events and wakes the poll_waitq; the
/// drain of the backing virtio device here is the backstop for events
/// that raced the BH.
fn evdev_file_read(file: &File, buf: &mut [u8]) -> isize {
    let client = match client_of_file(file) {
        Some(c) => c,
        None => return -9, // EBADF
    };
    let Some(device) = device_of_devno(client.devno) else {
        return -9; // EBADF
    };
    let node = client.devno.minor;

    let event_size = core::mem::size_of::<InputEvent>();
    if buf.is_empty() {
        return 0;
    }
    if buf.len() < event_size {
        return -22; // EINVAL
    }

    let nonblock = file.flags_bits() & crate::fs::file::FileFlags::O_NONBLOCK != 0;

    loop {
        // Poll for new events
        poll_virtio_events();

        let mut read = 0usize;
        while read + event_size <= buf.len() {
            let Some(event) = client.take_event() else {
                break;
            };
            // input:evdev_read — hop 2 of the input chain: a
            // userspace reader took this event off the node. The
            // reader's pid/comm ride the trace record's TASK-PID
            // column; the serial echo spells the pid out (the OH
            // rig reads its verdict off serial).
            if crate::trace::EVENT_EVDEV_READ.armed() {
                crate::trace::trace_evdev_read(node, event.type_, event.code, event.value);
            }
            // rux:inputtrace (retired dfx=inputtrace): the userspace READ hop — pid, which node,
            // how many events remained after this one. If this prints
            // during a gesture the delivery chain is complete and any
            // remaining failure is consumer-side semantics.
            if crate::trace::EVENT_INPUTTRACE.armed() {
                static RD_N: core::sync::atomic::AtomicU32 =
                    core::sync::atomic::AtomicU32::new(0);
                let rn = RD_N.fetch_add(1, Ordering::Relaxed);
                if rn < 40 {
                    let nm: alloc::vec::Vec<u8> = device
                        .name
                        .iter()
                        .take_while(|&&c| c != 0)
                        .copied()
                        .collect();
                    crate::pr_warn!(
                        "IN-READ #{} pid={} name={} type={} code={} val={} remain={}",
                        rn,
                        crate::process::current_pid(),
                        String::from_utf8_lossy(&nm),
                        event.type_,
                        event.code,
                        event.value,
                        client.complete_events() as u8
                    );
                }
            }
            // input:evdev_wake hunt: name the consumer even when the
            // read echo tears on the raw UART — one short line per pop
            // (budgeted), device name + remaining depth of this file's
            // queue.
            if crate::trace::EVENT_EVDEV_WAKE.armed() {
                use core::sync::atomic::{AtomicU64, Ordering};
                static POP_N: AtomicU64 = AtomicU64::new(0);
                let n = POP_N.fetch_add(1, Ordering::Relaxed);
                if input_echo_budget(n) {
                    let remain = client.complete_events();
                    let mut l = HuntLine::new();
                    l.push(b"INPOP[");
                    l.u64(n);
                    l.push(b"] ");
                    l.u64(crate::process::current_pid() as u64);
                    l.push(b" ");
                    for &c in device.name.iter().take_while(|&&c| c != 0).take(10) {
                        l.push(&[c]);
                    }
                    l.push(b" r=");
                    l.u64(remain as u64);
                    l.push(b"\n");
                    l.flush();
                }
            }
            // Copy event to buffer (bounds-checked byte-image write).
            let _ = crate::safety::bytes::write_at(buf, read, event);
            read += event_size;
        }
        if read > 0 {
            return read as isize;
        }
        if nonblock {
            return -11; // EAGAIN
        }
        if crate::signal::signal_pending() {
            return -4; // EINTR
        }
        if !sleep_ms_interruptible(EVDEV_READ_POLL_MS) {
            // No timer slot: yield rather than burn the CPU.
            crate::sched::yield_cpu();
        }
    }
}

/// Backstop poll interval for the blocking read sleep.
const EVDEV_READ_POLL_MS: u64 = 10;

/// rux:inputtrace (retired dfx=inputtrace): announce which node the guest opened. Also records
/// input:evdev_open (hop 2a of the input chain — a consumer opened the
/// node; pid/comm name the opener in the trace record header and the
/// serial echo). `node` is the devfs minor (64/65/66).
pub fn trace_open(dev: &EvdevDevice, file: &File, node: u32) {
    // The wake-drop hunt's opener latch (PPARK/PRET filter) — armed
    // with the same gate as the rest of the hunt echoes.
    if crate::trace::EVENT_EVDEV_OPEN.armed() {
        latch_opener_pid(crate::process::current_pid() as u32);
    }
    // The tracepoint is the policy instrument (the dfx print family was
    // deleted with the OH hunt-print sweep).
    if crate::trace::EVENT_EVDEV_OPEN.armed() {
        crate::trace::trace_evdev_open(node);
    }
}

/// evdev close function
fn evdev_file_close(file: &File) -> i32 {
    // Leave the device's registry (nothing is queued for this file any
    // more), release a grab held through this fd, and free the client
    // boxed at open.
    if let Some(ptr) = file.private_data_ptr() {
        // devfs_open stored a Box<Arc<EvdevClient>> (file-lifetime); the
        // audited INV-DRV-BOX edge reclaims it.
        let client = crate::drivers::edges::box_take(ptr as *mut Arc<EvdevClient>);
        let devno = client.devno;
        if let Some(dev) = device_of_devno(devno) {
            dev.detach_client(file.file_id);
        }
        if devno == DEV_EVDEV_KEYBOARD {
            if let Some(d) = EVDEV_KEYBOARD.get() {
                d.grabbed.store(false, Ordering::Release);
            }
        } else if devno == DEV_EVDEV_POINTER {
            if let Some(d) = EVDEV_POINTER.get() {
                d.grabbed.store(false, Ordering::Release);
            }
        }
        drop(client);
    }
    0
}

/// evdev poll function
///
/// A readiness query and nothing else: it reports the complete packets
/// in the file's own queue and the events waiting on the backing virtio device,
/// and it moves nothing. The events are taken off the device by the
/// interrupt's tasklet and by read(2).
///
/// Until 2026-12-08 this function drained the virtio queues and pushed
/// what it found. A push wakes every epoll instance watching the node,
/// and epoll_wait polls its watched files while holding its own
/// `entries` lock, so the wake took that lock again from the thread that
/// held it: multimodalinput spun in epoll_wake_trampoline with
/// interrupts off (hard lockup report), and the input tasklet then spun
/// on the device lock that thread still held.
fn evdev_file_poll(file: &File, events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;

    let client = match client_of_file(file) {
        Some(c) => c,
        None => return POLLERR,
    };
    let Some(device) = device_of_devno(client.devno) else {
        return POLLERR;
    };

    let mut ready = 0u16;
    if events & POLLIN != 0 {
        // A complete packet in THIS file's queue, or events waiting on the backing device (taken off it by read(2)).
        if client.has_packet() || super::queue_has_events(device.is_pointer) {
            ready |= POLLIN | POLLRDNORM;
        }
    }
    if events & POLLOUT != 0 {
        // The reference reports an evdev node always writable.
        ready |= POLLOUT | POLLWRNORM;
    }
    ready
}

// ============================================================================
// Poll-wait registration (P3: event-driven poll/select)
// ============================================================================

/// Register `task` on the device's poll wait queue; push_event wakes it.
pub fn evdev_poll_wait(file: &File, task: *mut crate::process::task::Task) -> bool {
    // SAFETY: dispatcher identity-checked the File against EVDEV_OPS;
    // private_data holds a DevNo installed at open and the EVDEV_* statics
    // outlive every file.
    match device_of_file(file) {
        Some(device) => {
            device
                .poll_waitq
                .add(crate::process::wait::WaitQueueEntry::new(task, false));
            // input:evdev_wake hunt: echo the park registration (names
            // WHO parks on the input nodes — the OH rig reads it off
            // serial). Same armed() gate as the verdict echo.
            if crate::trace::EVENT_EVDEV_WAKE.armed() {
                use core::sync::atomic::{AtomicU64, Ordering};
                static REG_N: AtomicU64 = AtomicU64::new(0);
                let n = REG_N.fetch_add(1, Ordering::Relaxed);
                if input_echo_budget(n) {
                    // SAFETY: task is the current task parking here (the
                    // wait-queue callback passes current's raw handle).
                    let pid = crate::sched::edges::task_shared(task).pid();
                    let mut l = HuntLine::new();
                    l.push(b"INPW[");
                    l.u64(n);
                    l.push(b"] reg pid=");
                    l.u64(pid as u64);
                    l.push(b" dev=");
                    for &c in device.name.iter().take_while(|&&c| c != 0).take(10) {
                        l.push(&[c]);
                    }
                    // f= correlates the registration with the open echo
                    // line (which node this file really is).
                    l.push(b" f=");
                    l.u64(file.file_id);
                    l.push(b"\n");
                    l.flush();
                }
            }
            true
        }
        None => false,
    }
}

/// Remove a registration added by evdev_poll_wait.
pub fn evdev_poll_unwait(file: &File, task: *mut crate::process::task::Task) {
    // SAFETY: same contract as evdev_poll_wait.
    if let Some(device) = device_of_file(file) {
        let dropped = device.poll_waitq.remove_count(task);
        if crate::trace::EVENT_EVDEV_WAKE.armed() {
            use core::sync::atomic::{AtomicU64, Ordering};
            static UNREG_N: AtomicU64 = AtomicU64::new(0);
            let n = UNREG_N.fetch_add(1, Ordering::Relaxed);
            // d>1 is the pointer-recycling theft signature: this task
            // registered at most ONE entry on this queue per poll round,
            // so a remove dropping more says a stale entry from a DEAD
            // previous owner of the same Task address was stripped too
            // (exit leak + page recycle). With the R127 (ptr, pid) key a
            // live task's remove can no longer strip a predecessor's
            // entries, so d>1 now names either a dup-fd double
            // registration (legitimate) or a keying bug — print those
            // unconditionally (not just inside the budget).
            let steal = dropped > 1;
            if steal || input_echo_budget(n) {
                // SAFETY: task is the current task leaving the wait.
                let pid = crate::sched::edges::task_shared(task).pid();
                let mut l = HuntLine::new();
                l.push(b"INPW[");
                l.u64(n);
                l.push(b"] unreg pid=");
                l.u64(pid as u64);
                l.push(b" dev=");
                for &c in device.name.iter().take_while(|&&c| c != 0).take(10) {
                    l.push(&[c]);
                }
                l.push(b" d=");
                l.u64(dropped as u64);
                l.push(b" f=");
                l.u64(file.file_id);
                if steal {
                    l.push(b" MULTI");
                }
                l.push(b"\n");
                l.flush();
            }
        }
    }
}

/// Event type constants from <uapi/linux/input.h> needed by the write path.
const EV_SYN: u16 = 0x00;
const EV_LED: u16 = 0x11;

/// evdev write function
///
/// Linux semantics (drivers/input/evdev.c evdev_write): the buffer must be
/// a positive multiple of sizeof(struct input_event); each record is handed
/// to the input core, which silently drops events the device cannot take
/// and keeps LED/SND state for EVIOCGLED/EVIOCGSND. X servers write EV_LED
/// + SYN_REPORT packets here whenever core keyboard LED state changes —
/// returning an error (the old no-write-op EBADF) made every
/// xf86-input-evdev LED update log "(EE) Failed to set keyboard controls:
/// Bad file descriptor".
fn evdev_file_write(file: &File, buf: &[u8]) -> isize {
    // SAFETY: private_data contains a valid DevNo pointer set during device
    // open; the EVDEV_* statics are initialized by init_evdev() before any
    // file operations can occur.
    let device = match device_of_file(file) {
        Some(d) => d,
        None => return -9, // EBADF
    };

    let event_size = core::mem::size_of::<InputEvent>();
    if buf.is_empty() || buf.len() % event_size != 0 {
        return -22; // EINVAL
    }

    for chunk in buf.chunks(event_size) {
        // InputEvent is repr(C) with no padding: the byte view parses
        // in place.
        let (sec, rest) = chunk.split_at(8);
        let (usec, rest) = rest.split_at(8);
        let (tycode, val) = rest.split_at(4);
        let type_ = u16::from_ne_bytes([tycode[0], tycode[1]]);
        let code = u16::from_ne_bytes([tycode[2], tycode[3]]);
        let value = i32::from_ne_bytes([val[0], val[1], val[2], val[3]]);
        let _ = (sec, usec); // client-supplied timestamps are advisory

        if type_ == EV_LED && code < 32 {
            if value != 0 {
                device.led_state.fetch_or(1 << code, Ordering::AcqRel);
            } else {
                device.led_state.fetch_and(!(1 << code), Ordering::AcqRel);
            }
        }
        // Everything else (including the trailing EV_SYN/SYN_REPORT) needs
        // no action: there is no hardware to inject into, and Linux's input
        // core equally ignores events without a capable handler.
    }
    buf.len() as isize
}

/// evdev FileOps
pub static EVDEV_OPS: FileOps = FileOps::builder()
    .read(evdev_file_read)
    .write(evdev_file_write)
    .close(evdev_file_close)
    .poll(evdev_file_poll)
    .build();

// ============================================================================
// ioctl (per-file, dispatched from sys_ioctl via ops identity)
// ============================================================================

/// evdev ioctl entry — returns None when `file` is not an evdev node so the
/// generic ioctl path can continue.
///
/// Mirrors drivers/input/evdev.c: data-returning ioctls succeed with 0
/// (put_user/copy_to_user style), unknown requests get ENOTTY.
pub fn evdev_file_ioctl(file: &File, cmd: u32, arg: usize) -> Option<i64> {
    // Dispatch on the file's ops identity (pty_ioctl / is_fb_file pattern).
    if !file.get_ops().map_or(false, |ops| {
        core::ptr::eq(ops as *const _, &EVDEV_OPS as *const _)
    }) {
        return None;
    }

    // rux:inputtrace (retired dfx=inputtrace): the capability probe — what we hand to the input
    // framework for classification. A device whose EVIOCGBIT(0) misses
    // EV_SYN/EV_KEY/EV_ABS, or whose name/id ioctls return garbage, is
    // rejected by consumers after open (opened-but-never-read is the
    // signature). Budgeted, first 30 ioctls per boot.
    if crate::trace::EVENT_INPUTTRACE.armed() {
        static IO_N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
        let n = IO_N.fetch_add(1, Ordering::Relaxed);
        if n < 400 && (cmd >> 30) == 2 {
            // _IOR reads: EVIOCG* family
            let nm: alloc::vec::Vec<u8> = device_of_file(file)
                .map(|d| {
                    d.name
                        .iter()
                        .take_while(|&&c| c != 0)
                        .copied()
                        .collect()
                })
                .unwrap_or_default();
            crate::pr_warn!(
                "IN-IOCTL #{} pid={} name={} cmd={:#x}",
                n,
                crate::process::current_pid(),
                alloc::string::String::from_utf8_lossy(&nm),
                cmd
            );
        }
    }

    // SAFETY: the EVDEV_* statics are initialized by init_evdev() before
    // any file operations can occur; device_of_file validates the DevNo.
    let device = match device_of_file(file) {
        Some(d) => d,
        None => return Some(-9), // EBADF
    };

    /// Copy `data` out honoring the length encoded in the ioctl command.
    /// Returns the ioctl return value.
    fn copy_out(arg: usize, cmd: u32, data: &[u8]) -> i64 {
        use crate::arch::uaccess::{access_ok, copy_to_user};
        let len = ioc_size(cmd).min(data.len());
        if len == 0 {
            return 0;
        }
        if !access_ok(arg, len) {
            return -14; // EFAULT
        }
        // SAFETY: arg validated with access_ok(len); data is a kernel buffer.
        if crate::arch::uaccess_safe::copy_out(arg, &data[..len]) > 0 {
            return -14; // EFAULT
        }
        0
    }

    let nr = ioc_nr(cmd);
    let dir = ioc_dir(cmd);

    let ret: i64 = match (nr, dir) {
        (NR_VERSION, IOC_READ) => copy_out(arg, cmd, &0x010001u32.to_ne_bytes()), // EV_VERSION
        (NR_ID, IOC_READ) => copy_out(
            arg,
            cmd,
            &{
                // SAFETY: InputId is repr(C), Copy; transmute-free byte view.
                let id = device.id;
                let mut b = [0u8; 8];
                b[0..2].copy_from_slice(&id.bustype.to_ne_bytes());
                b[2..4].copy_from_slice(&id.vendor.to_ne_bytes());
                b[4..6].copy_from_slice(&id.product.to_ne_bytes());
                b[6..8].copy_from_slice(&id.version.to_ne_bytes());
                b
            },
        ),
        (NR_NAME, IOC_READ) => {
            // NUL-terminated device name, truncated to the caller's buffer.
            let len = ioc_size(cmd);
            let name_len = device.name.iter().position(|&c| c == 0).unwrap_or(31) + 1;
            if len == 0 {
                0
            } else {
                copy_out(arg, cmd, &device.name[..name_len.min(32)])
            }
        }
        (NR_PHYS, IOC_READ) | (NR_UNIQ, IOC_READ) => {
            // No physical path / unique id on virtio-input: empty string.
            let len = ioc_size(cmd);
            if len == 0 {
                0
            } else {
                copy_out(arg, cmd, &[0u8])
            }
        }
        (NR_PROP, IOC_READ) => {
            // The input property bitmap (input_dev::propbit), INPUT_PROP_CNT
            // bits in the low bytes; the rest of the caller's buffer is zero.
            let len = ioc_size(cmd);
            if len == 0 {
                0
            } else {
                let mut props = [0u8; 32];
                props[..4].copy_from_slice(&device.prop_bytes());
                copy_out(arg, cmd, &props[..len.min(32)])
            }
        }
        (NR_REP_GET, IOC_READ) => {
            // Repeat settings {delay, period} in ms (kernel defaults).
            let rep = [250u32, 33u32];
            let mut b = [0u8; 8];
            b[0..4].copy_from_slice(&rep[0].to_ne_bytes());
            b[4..8].copy_from_slice(&rep[1].to_ne_bytes());
            copy_out(arg, cmd, &b)
        }
        (NR_REP_SET, IOC_WRITE) => 0,
        (NR_KEY_STATE, IOC_READ) | (NR_LED_STATE, IOC_READ) | (NR_SND_STATE, IOC_READ)
        | (NR_SW_STATE, IOC_READ) => {
            // Live state bitmap. LED bits track EV_LED writes (Linux
            // input-core semantics); key/sound/switch are not tracked and
            // report "all clear" — advisory, as on any kernel without
            // stateful drivers.
            let len = ioc_size(cmd);
            if len == 0 {
                0
            } else {
                let state = if nr == NR_LED_STATE {
                    device.led_state.load(Ordering::Acquire)
                } else {
                    0
                };
                let mut b = [0u8; 32];
                b[..4].copy_from_slice(&state.to_ne_bytes());
                copy_out(arg, cmd, &b[..len.min(32)])
            }
        }
        (NR_GRAB, IOC_WRITE) => {
            // arg is the grab flag passed by value (not a pointer).
            if arg != 0 {
                if device.grabbed.swap(true, Ordering::AcqRel) {
                    // Already grabbed by another client.
                    -16 // EBUSY
                } else {
                    0
                }
            } else {
                device.grabbed.store(false, Ordering::Release);
                0
            }
        }
        (NR_SCLOCKID, IOC_WRITE) => {
            // Accept the clock switch request; timestamps already come from
            // the monotonic CLINT timer.
            0
        }
        _ => {
            if (NR_BIT_BASE..NR_BIT_BASE + 0x20).contains(&nr) && dir == IOC_READ {
                // EVIOCGBIT(ev, len) for ev in 0..=0x1f (EV_MAX). Types we
                // carry bitmaps for answer from the virtio config; the rest
                // return an all-zero bitmap (success) like Linux — libevdev
                // probes every type and treats ENOTTY as an error.
                let ev = (nr - NR_BIT_BASE) as usize;
                if ev == 0 {
                    let types = evtype_bitmap(&device.ev_bits);
                    if crate::trace::EVENT_INPUTTRACE.armed() {
                        static TY_N: core::sync::atomic::AtomicU32 =
                            core::sync::atomic::AtomicU32::new(0);
                        let tn = TY_N.fetch_add(1, Ordering::Relaxed);
                        if tn < 12 {
                            let nm: alloc::vec::Vec<u8> = device
                                .name
                                .iter()
                                .take_while(|&&c| c != 0)
                                .copied()
                                .collect();
                            crate::pr_warn!(
                                "IN-TYPEBITS #{} pid={} name={} types={:#04x}",
                                tn,
                                crate::process::current_pid(),
                                alloc::string::String::from_utf8_lossy(&nm),
                                types[0]
                            );
                        }
                    }
                    copy_out(arg, cmd, &types)
                } else if ev < BIT_TYPES {
                    copy_out(arg, cmd, &device.ev_bits[ev])
                } else {
                    let len = ioc_size(cmd);
                    if len == 0 {
                        0
                    } else {
                        copy_out(arg, cmd, &[0u8; 32][..len.min(32)])
                    }
                }
            } else if let Some(axis) = eviocgabs_axis(cmd) {
                // EVIOCGABS(abs): every axis up to ABS_MAX, the device's
                // record for it (zeros when none was installed).
                match device.absinfo_of(axis) {
                    Some(info) => {
                        let mut b = [0u8; 24];
                        b[0..4].copy_from_slice(&info.value.to_ne_bytes());
                        b[4..8].copy_from_slice(&info.minimum.to_ne_bytes());
                        b[8..12].copy_from_slice(&info.maximum.to_ne_bytes());
                        b[12..16].copy_from_slice(&info.fuzz.to_ne_bytes());
                        b[16..20].copy_from_slice(&info.flat.to_ne_bytes());
                        b[20..24].copy_from_slice(&info.resolution.to_ne_bytes());
                        copy_out(arg, cmd, &b)
                    }
                    None => -22, // EINVAL: the device has no absolute axes
                }
            } else {
                -25 // ENOTTY
            }
        }
    };
    Some(ret)
}

// ============================================================================
// Initialization and registration
// ============================================================================

/// Format a capability bitmap the way Linux `input_print_bitmap()` prints
/// it into uevent env vars and /sys capabilities attrs: space-separated
/// lowercase-hex 64-bit words, most-significant word FIRST, leading zero
/// words skipped, always at least one word.
///
/// OH's libudev shim parses exactly this format (BitVector reads hex
/// u64 words high-word-first and reverses them), and libinput derives the
/// ID_INPUT_KEYBOARD / ID_INPUT_MOUSE / ... tags from those lines to
/// decide whether a device is usable at all.
pub fn format_input_bitmap(bits: &[u8]) -> String {
    fn word_at(bits: &[u8], w: usize) -> u64 {
        let mut word: u64 = 0;
        for i in 0..8 {
            let idx = w * 8 + i;
            if idx < bits.len() {
                word |= (bits[idx] as u64) << (8 * i);
            }
        }
        word
    }

    let words = (bits.len() + 7) / 8;
    let mut hi = words;
    while hi > 1 && word_at(bits, hi - 1) == 0 {
        hi -= 1;
    }

    use core::fmt::Write as _;
    let mut out = String::new();
    for w in (0..hi).rev() {
        if !out.is_empty() {
            out.push(' ');
        }
        let _ = write!(out, "{:x}", word_at(bits, w));
    }
    if out.is_empty() {
        out.push('0');
    }
    out
}

/// Build the sysfs registration (input_dev + event node pair) for one
/// evdev device from the same capability bitmaps EVIOCGBIT serves, so the
/// sysfs view and the ioctl view can never disagree.
pub(crate) fn sysfs_registration(
    input_name: &str,
    event_name: &str,
    devno: DevNo,
    device: &EvdevDevice,
) -> crate::fs::sysfs::InputEventReg {
    let name_len = device.name.iter().position(|&c| c == 0).unwrap_or(31);
    let dev_name = String::from(core::str::from_utf8(&device.name[..name_len]).unwrap_or("virtio input"));

    // EV word: which event types exist (bits 0..EV_MAX live in one word).
    let types = evtype_bitmap(&device.ev_bits);
    let ev = format_input_bitmap(&types[..8.min(types.len())]);

    // KEY/REL/ABS words only when the type is supported (Linux
    // input_dev_uevent emits the bitmap line only for set types).
    let type_bit = |t: usize| types[0] & (1u8 << (t & 7)) != 0;
    let key = if type_bit(EV_KEY as usize) {
        format_input_bitmap(&device.ev_bits[1])
    } else {
        String::new()
    };
    let rel = if type_bit(EV_REL as usize) {
        format_input_bitmap(&device.ev_bits[2])
    } else {
        String::new()
    };
    let abs = if type_bit(EV_ABS as usize) {
        format_input_bitmap(&device.ev_bits[3])
    } else {
        String::new()
    };

    crate::fs::sysfs::InputEventReg {
        input_name: String::from(input_name),
        event_name: String::from(event_name),
        major: devno.major,
        minor: devno.minor,
        dev_name,
        bustype: device.id.bustype as u32,
        vendor: device.id.vendor as u32,
        product: device.id.product as u32,
        version: device.id.version as u32,
        prop: format_input_bitmap(&device.prop_bytes()),
        ev,
        key,
        rel,
        abs,
    }
}

/// Initialize evdev devices and register to devfs
pub fn init_evdev() {
    // Called once during kernel init (INV-SLOT-1/2: OnceSlot owns the
    // publication). Pull the capability bitmaps straight from the virtio
    // devices' config space (what a Linux guest would register), with the
    // previously-hardcoded bitmaps as fallback when the config read
    // yields nothing.
    EVDEV_KEYBOARD.publish_with_addr(|_| {
        let mut dev = EvdevDevice::new(b"VirtIO Keyboard", false);
        fill_capabilities(&mut dev, &super::INPUT_KEYBOARD, false);
        dev
    });
    EVDEV_POINTER.publish_with_addr(|_| {
        let mut dev = EvdevDevice::new(b"VirtIO Tablet", true);
        fill_capabilities(&mut dev, &super::INPUT_POINTER, true);
        dev
    });

    // Register device operations
    devfs::registry::register_char_device(DEV_EVDEV_KEYBOARD, &EVDEV_OPS)
        .expect("Failed to register keyboard evdev");
    devfs::registry::register_char_device(DEV_EVDEV_POINTER, &EVDEV_OPS)
        .expect("Failed to register pointer evdev");

    // Create device nodes
    devfs::mknod("/input/event0", DEV_EVDEV_KEYBOARD, 0o666)
        .expect("Failed to create /dev/input/event0");
    devfs::mknod("/input/event1", DEV_EVDEV_POINTER, 0o666)
        .expect("Failed to create /dev/input/event1");
    devfs::mknod("/input/event2", crate::fs::dev_t::DEV_EVDEV_TOUCHSCREEN, 0o666)
        .expect("Failed to create /dev/input/event2");

    // U3: registration-time sysfs entries + "add" uevents. The
    // two-kobject layout (inputN/eventM) mirrors Linux input_register_dev:
    // the inputN uevent carries PRODUCT/NAME/EV/KEY/... which OH's libudev
    // shim and libinput need to tag the device ID_INPUT_KEYBOARD etc.;
    // DEVNAME is "input/event0" — the /dev-relative node path.
    let kbd_reg = EVDEV_KEYBOARD
        .get()
        .map(|d| sysfs_registration("input0", "event0", DEV_EVDEV_KEYBOARD, d));
    let ptr_reg = EVDEV_POINTER
        .get()
        .map(|d| sysfs_registration("input1", "event1", DEV_EVDEV_POINTER, d));
    if let Some(reg) = kbd_reg {
        crate::fs::sysfs::register_input_event(&reg);
    }
    if let Some(reg) = ptr_reg {
        crate::fs::sysfs::register_input_event(&reg);
    }
    if touch_twin_requested() {
        init_touch_twin();
    }
}

/// The tests of the touchscreen twin ask for it themselves: the suite
/// boots without the parameter.
#[cfg(feature = "unit-test")]
pub fn init_touch_twin_for_tests() {
    if evdev_touchscreen().is_none() {
        init_touch_twin();
    }
}

/// Whether the boot asks for the touchscreen twin of the pointer
/// device (virtio_input.touch_twin=1).
pub fn touch_twin_requested() -> bool {
    crate::cmdline::get_param("virtio_input.touch_twin").is_some_and(|v| v != "0" && !v.is_empty())
}

/// The touchscreen twin of the pointer device, for systems whose input
/// stack reads a tablet as a touchscreen (the OpenHarmony image: its
/// multimodalinput starts the launcher's swipe only on a device with
/// touch capabilities). It is made only when the boot asks for it: the
/// twin repeats every pointer event as a touch, and a desktop takes the
/// machine for a tablet — the login screen of Ubuntu ignored the
/// pointer while the twin was there (2026-12-10), and showed its
/// on-screen keyboard on every text field. A node per device is the
/// reference's rule too: a touchscreen is touch hardware.
fn init_touch_twin() {
    EVDEV_TOUCHSCREEN.publish_with_addr(|_| {
        let mut dev = EvdevDevice::new(b"VirtIO Touchscreen", true);
        // KEY bitmap: BTN_TOUCH = 0x14a, as a touchscreen declares it
        // and nothing else. The node also declared BTN_LEFT until
        // 2026-12-08; with ABS_X/ABS_Y and a mouse button the input_id
        // classification of the OH image (udev_device.cpp,
        // CheckPointers) tags the device as a mouse as well: the mouse
        // rule reads ABS_X/ABS_Y and a mouse button and comes first. A
        // mouse tag makes the input service count the node as a pointer
        // device. The node never sends a mouse button; the tablet node
        // is the pointer.
        let mut key_bits = [0u8; 96];
        key_bits[0x14a / 8] |= 1 << (0x14a % 8); // BTN_TOUCH
        dev.set_ev_bits(1, &key_bits); // EV_KEY
        // ABS bitmap: ABS_MT_POSITION_X=0x35, ABS_MT_POSITION_Y=0x36
        let mut abs_bits = [0u8; 96];
        abs_bits[0x35 / 8] |= 1 << (0x35 % 8); // ABS_MT_POSITION_X
        abs_bits[0x36 / 8] |= 1 << (0x36 % 8); // ABS_MT_POSITION_Y
        abs_bits[0x00 / 8] |= 1 << (0x00 % 8); // ABS_X
        abs_bits[0x01 / 8] |= 1 << (0x01 % 8); // ABS_Y
        dev.set_ev_bits(3, &abs_bits); // EV_ABS
        // Copy axis ranges from the pointer device. The MT axes
        // (0x35/0x36) MUST carry the same range as ABS_X/Y: consumers
        // (OH multimodalinput) read each axis's min/max via EVIOCGABS
        // to map events into screen space — an MT axis with no absinfo
        // reads as min=max=0 and every MT position clamps to (0,0),
        // killing the swipe gesture even though the events flow.
        dev.set_absinfo(0, 0, 32767, 0, 0, 0);  // ABS_X
        dev.set_absinfo(1, 0, 32767, 0, 0, 0);  // ABS_Y
        dev.set_absinfo(0x35, 0, 32767, 0, 0, 0); // ABS_MT_POSITION_X
        dev.set_absinfo(0x36, 0, 32767, 0, 0, 0); // ABS_MT_POSITION_Y
        // A direct-input device. The input_id classification of udev
        // (and the OH image's copy of it) reads INPUT_PROP_DIRECT to
        // tell a touchscreen from an absolute pointer: a device with
        // BTN_TOUCH and ABS_MT_POSITION_X/Y is a touchscreen only when
        // the bit is set; without it the node is tagged as a mouse or as
        // nothing, and libinput attaches no touch interface to it.
        dev.set_prop_bits(INPUT_PROP_DIRECT);
        dev
    });
    devfs::registry::register_char_device(
        crate::fs::dev_t::DEV_EVDEV_TOUCHSCREEN,
        &EVDEV_OPS,
    )
    .expect("Failed to register touchscreen evdev");
    devfs::mknod("/input/event2", crate::fs::dev_t::DEV_EVDEV_TOUCHSCREEN, 0o666)
        .expect("Failed to create /dev/input/event2");
    // The touchscreen needs the same sysfs presence: OH's input stack
    // enumerates devices through /sys/class/input (ID_INPUT_TOUCHSCREEN +
    // the uevent), so a touchscreen with a /dev node but no sysfs entry
    // is invisible to multimodalinput — the swipe gesture never starts.
    let ts_reg = EVDEV_TOUCHSCREEN
        .get()
        .map(|d| sysfs_registration("input2", "event2", crate::fs::dev_t::DEV_EVDEV_TOUCHSCREEN, d));
    if let Some(reg) = ts_reg {
        crate::fs::sysfs::register_input_event(&reg);
    }
}

/// Fill an evdev device's capability bitmaps from the backing virtio
/// device (locks the INPUT_* static and reads its config space).
fn fill_capabilities(
    dev: &mut EvdevDevice,
    virt_dev: &Spinlock<Option<super::VirtioInputDevice>>,
    is_pointer: bool,
) {
    let mut bits = [[0u8; BITS_LEN]; BIT_TYPES];
    let mut have_any = false;
    {
        let mut guard = virt_dev.lock();
        if let Some(ref mut vd) = *guard {
            for ev in 0..BIT_TYPES {
                if vd.read_ev_bitmap(ev as u8, &mut bits[ev]) > 0 {
                    have_any = true;
                }
            }
            // Absolute axes: read ABS_INFO for X/Y.
            if let Some([min, max, fuzz, flat, res]) = vd.read_absinfo(ABS_X as u8) {
                dev.set_absinfo(0, min as i32, max as i32, fuzz as i32, flat as i32, res as i32);
            }
            if let Some([min, max, fuzz, flat, res]) = vd.read_absinfo(ABS_Y as u8) {
                dev.set_absinfo(1, min as i32, max as i32, fuzz as i32, flat as i32, res as i32);
            }
        }
    }

    if !have_any {
        // Config space unreadable: report what the driver actually emits.
        bits[0][0] = 1; // EV_SYN/SYN_REPORT
        if is_pointer {
            // BTN_LEFT/RIGHT/MIDDLE = 0x110..0x112
            bits[1][0x110 / 8] = 0b0000_0111;
            bits[2][0] = 0x03; // REL_X | REL_Y
            bits[2][1] = 0x01; // REL_WHEEL (0x08)
            bits[3][0] = 0x03; // ABS_X | ABS_Y
            dev.set_absinfo(0, 0, 32767, 0, 0, 0);
            dev.set_absinfo(1, 0, 32767, 0, 0, 0);
        } else {
            // Standard keyboard keys 0x01..=0x58.
            for code in 1u16..=0x58 {
                bits[1][(code / 8) as usize] |= 1 << (code % 8);
            }
        }
    }

    for (ev, b) in bits.iter().enumerate() {
        dev.set_ev_bits(ev, b);
    }
}

/// The finger is down on the touchscreen node: set by BTN_TOUCH (or
/// BTN_LEFT, which the tablet reports for the pointer button) going down,
/// cleared when it goes up.
static TS_TOUCH_DOWN: AtomicBool = AtomicBool::new(false);
/// The current frame of the touchscreen node has events: its SYN_REPORT
/// is sent, with the end-of-contact marker when the finger is down.
static TS_FRAME_OPEN: AtomicBool = AtomicBool::new(false);
/// The pointer reported a position. A relative pointer never does.
static TS_HAVE_POS: AtomicBool = AtomicBool::new(false);
/// The last pointer position the tablet reported.
static TS_LAST_X: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);
static TS_LAST_Y: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);

/// Derive the frames of the touchscreen node from one event of the
/// pointer node.
///
/// The node speaks protocol A (type A): it declares no ABS_MT_SLOT, so
/// the events of one contact end with SYN_MT_REPORT and the frame ends
/// with SYN_REPORT. Protocol A has no hover: a frame carries a contact
/// only while the finger is down. A reader that converts protocol A to
/// slots (mtdev, which libinput uses for a device without ABS_MT_SLOT)
/// counts a contact when it reads the SYN_MT_REPORT that closes it, and
/// libinput begins a touch for every contact of such a device. So:
///
/// - while the button is up, nothing is sent (until 2026-12-08 the
///   marker went into every frame, and the first pointer move without a
///   button began a touch that never ended);
/// - the frame that presses the button carries the latest position the
///   tablet reported (the device reports the position of a frame before
///   its button), BTN_TOUCH and the marker;
/// - while the button is down, every frame carries the position and the
///   marker;
/// - the frame that releases the button carries BTN_TOUCH and ends with
///   SYN_REPORT alone, which ends the contact;
/// - a pointer that reported no position (a relative mouse) puts nothing
///   on the node: its button is the mouse button of the pointer node, and
///   a contact made from it has no position to carry. Until 2026-12-09
///   the button of a mouse opened a contact at (0, 0) next to every
///   click, and the input stack of the OH image then took one click for
///   two sources: the swipe of the lock screen did not unlock, and a
///   click on the home screen or in the task list did nothing.
fn mirror_touchscreen(ts: &EvdevDevice, event: InputEvent) {
    use core::sync::atomic::Ordering::Relaxed;
    match (event.type_, event.code) {
        (EV_ABS, ABS_X) | (EV_ABS, ABS_Y) => {
            TS_HAVE_POS.store(true, Relaxed);
            if event.code == ABS_X {
                TS_LAST_X.store(event.value, Relaxed);
            } else {
                TS_LAST_Y.store(event.value, Relaxed);
            }
            if TS_TOUCH_DOWN.load(Relaxed) {
                ts.push_event(position_event(event));
                TS_FRAME_OPEN.store(true, Relaxed);
            }
        }
        (EV_KEY, BTN_LEFT) | (EV_KEY, BTN_TOUCH) => {
            if !TS_HAVE_POS.load(Relaxed) {
                return;
            }
            let down = event.value != 0;
            let was_down = TS_TOUCH_DOWN.swap(down, Relaxed);
            if down && !was_down {
                let last = InputEvent {
                    tv_sec: event.tv_sec,
                    tv_usec: event.tv_usec,
                    type_: EV_ABS,
                    code: ABS_MT_POSITION_X,
                    value: TS_LAST_X.load(Relaxed),
                };
                ts.push_event(last);
                ts.push_event(InputEvent {
                    code: ABS_MT_POSITION_Y,
                    value: TS_LAST_Y.load(Relaxed),
                    ..last
                });
            }
            let mut touch = event;
            touch.code = BTN_TOUCH;
            ts.push_event(touch);
            TS_FRAME_OPEN.store(true, Relaxed);
        }
        (EV_SYN, SYN_REPORT) => {
            if TS_FRAME_OPEN.swap(false, Relaxed) {
                if TS_TOUCH_DOWN.load(Relaxed) {
                    ts.push_event(InputEvent {
                        code: SYN_MT_REPORT,
                        value: 0,
                        ..event
                    });
                }
                ts.push_event(event);
            }
        }
        _ => {}
    }
}

/// One position of the pointer node as the touchscreen node reports it:
/// ABS_X and ABS_Y become ABS_MT_POSITION_X and ABS_MT_POSITION_Y.
fn position_event(event: InputEvent) -> InputEvent {
    let mut position = event;
    position.code = if event.code == ABS_X {
        ABS_MT_POSITION_X
    } else {
        ABS_MT_POSITION_Y
    };
    position
}

/// Push event to evdev device
pub fn push_input_event(is_pointer: bool, event: InputEvent) {
    // input:input_event — hop 1 of the input chain: the event crossed
    // from the virtio virtqueue into the kernel input core. The armed()
    // check inside the generated call is the one relaxed load this adds
    // when the event is off; the serial echo re-checks armed() so it
    // rides the same enable path (trace_event=).
    if crate::trace::EVENT_INPUT_EVENT.armed() {
        crate::trace::trace_input_event(
            if is_pointer { "ptr" } else { "kbd" },
            event.type_,
            event.code,
            event.value,
        );
    }
    // Keyboard events feed the Ctrl-Alt-Del detector (SA_CAD semantics):
    // track Ctrl/Alt state and latch on a Delete press with both held.
    // Called from the evdev read/poll path — task context — but latching
    // only (atomic stores) keeps it safe from any context; execution
    // happens in cad_deliver_pending() on the next return to user.
    if !is_pointer {
        cad_detect(event);
    }
    // (Registry access through the audited accessors; event delivery
    // serializes through each device's internal lock.)
    if is_pointer {
        if let Some(dev) = evdev_pointer() {
            dev.push_event(event);
        }
        // Mirror to the touchscreen (protocol A frames, see
        // `mirror_touchscreen`).
        if let Some(ts) = evdev_touchscreen() {
            mirror_touchscreen(ts, event);
        }
    } else {
        if let Some(dev) = evdev_keyboard() {
            dev.push_event(event);
        }
    }
}

// ============================================================================
// input:* tracepoint serial echo (OH input-chain hunts)
// ============================================================================
//
// The OH image gives the hunts no in-guest way to read tracefs (no
// shell on the serial console, debugfs not mounted), so the per-hop
// verdict is read off the serial log. When the input tracepoints are
// armed — through the reference's `trace_event=` boot parameter, the
// unified-framework enable path (not a legacy switch) — each traced hop
// ALSO echoes one budgeted line through uart_putc_raw (the raw UART
// path that is deliberately not compiled out of release builds; safe
// from the softirq tasklet context push_input_event runs in). Off by
// default exactly like the tracepoints themselves. Hand-rolled number
// formatting, no allocation: these fire from the input tasklet BH.

/// Serial-echo budget per class: first 300 lines in full, then every
/// 25th (a phantom event flood must not wedge the console; a quiet
/// injection window prints every line).
fn input_echo_budget(n: u64) -> bool {
    n < 300 || n % 25 == 0
}

/// Line-staging buffer for the hunt echoes (R127 wake-drop round): the
/// per-byte uart_putc_raw writes interleaved CHAR-BY-CHAR when two CPUs
/// echoed concurrently (r3's "IINPWCK_[11_7665]" mangling — two whole
/// lines lost), so the verdict lines are now staged into a stack buffer
/// and flushed as ONE critical section under a dedicated echo lock.
/// irqsave: the wake-side echoes fire from the input tasklet (BH).
static HUNT_ECHO_LOCK: crate::sync::spinlock::Spinlock<()> =
    crate::sync::spinlock::Spinlock::new(());

pub(crate) struct HuntLine {
    buf: [u8; 192],
    n: usize,
}

impl HuntLine {
    pub(crate) const fn new() -> Self {
        Self { buf: [0; 192], n: 0 }
    }
    pub(crate) fn push(&mut self, s: &[u8]) {
        for &b in s {
            if self.n < self.buf.len() {
                self.buf[self.n] = b;
                self.n += 1;
            }
        }
    }
    pub(crate) fn u64(&mut self, v: u64) {
        let mut tmp = [0u8; 20];
        let mut k = 0usize;
        let mut x = v;
        if x == 0 {
            tmp[k] = b'0';
            k = 1;
        } else {
            while x > 0 && k < tmp.len() {
                tmp[k] = b'0' + (x % 10) as u8;
                x /= 10;
                k += 1;
            }
        }
        for i in (0..k).rev() {
            self.push(&[tmp[i]]);
        }
    }
    pub(crate) fn flush(&mut self) {
        if self.n == 0 {
            return;
        }
        let _g = HUNT_ECHO_LOCK.lock_irqsave();
        // obs-hygiene: the burst rides the taskdump funnel's emit-lock
        // coordination (one atomic write vs printk records too — the
        // kmsg-flood splice class), not the bare per-byte raw writes.
        crate::debug::taskdump::line_atomic_write(&self.buf[..self.n]);
        self.n = 0;
    }
}

// ============================================================================
// Ctrl-Alt-Del detection (virtio-keyboard)
// ============================================================================

/// Modifier state for the CAD detector (bit flags, IRQ-safe atomics not
/// needed: push_input_event callers hold no shared state and the worst
/// race is a missed/extra detection on a simultaneous key event).
static CAD_MOD_CTRL: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);
static CAD_MOD_ALT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Track Ctrl/Alt and latch a Ctrl-Alt-Del: a Delete PRESS while at least
/// one Ctrl and one Alt are down (left or right either). Value semantics
/// per input.h: 0 = release, 1 = press, 2 = autorepeat (repeat counts —
/// a held Delete keeps telling the user wants out).
fn cad_detect(event: InputEvent) {
    if event.type_ != EV_KEY {
        return;
    }
    match event.code {
        super::event::KEY_LEFTCTRL | super::event::KEY_RIGHTCTRL => {
            CAD_MOD_CTRL.store(event.value != 0, core::sync::atomic::Ordering::Release);
        }
        super::event::KEY_LEFTALT | super::event::KEY_RIGHTALT => {
            CAD_MOD_ALT.store(event.value != 0, core::sync::atomic::Ordering::Release);
        }
        super::event::KEY_DELETE if event.value != 0 => {
            if CAD_MOD_CTRL.load(core::sync::atomic::Ordering::Acquire)
                && CAD_MOD_ALT.load(core::sync::atomic::Ordering::Acquire)
            {
                crate::process::reboot::ctrl_alt_del_latch();
            }
        }
        _ => {}
    }
}

/// Take the events off the virtio queues and deliver them (the read
/// path's backstop for events that raced the tasklet): collected under
/// the device locks, delivered after both are dropped, the same split
/// as the input tasklet. Each pass takes at least one event off a queue
/// or returns, and a queue holds at most 64, so the loop ends.
fn poll_virtio_events() {
    const BURST: usize = 16;
    let mut kbd = [InputEvent::default(); BURST];
    let mut ptr = [InputEvent::default(); BURST];
    loop {
        let (n_kbd, n_ptr) = super::collect_events(&mut kbd, &mut ptr);
        if n_kbd == 0 && n_ptr == 0 {
            return;
        }
        super::deliver_events(&kbd[..n_kbd], &ptr[..n_ptr]);
    }
}
