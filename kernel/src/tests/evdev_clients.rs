//! Every open file description of an evdev node has its own event queue.
//!
//! The reference keeps a ring per `struct evdev_client` and passes each
//! event to every client of the node; a read returns whole packets out of
//! the calling file's ring, and a ring that overflows drops what was not
//! read and queues SYN_DROPPED for the reader. Until 2026-12-09 a Rux
//! node had one queue for all of its open files and a read took a single
//! event from it, so with two readers the first one took every event and
//! the other saw none: on Ubuntu 24.04 systemd-logind, which reads every
//! device that carries the power keys, took each key event of the display
//! manager's X server, and the login screen ignored the keyboard. A node
//! also registered at most four open files for the epoll notification.
//!
//! The tests below push events to a device and read what each attached
//! file has queued.

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;
use crate::drivers::input::event::{InputEvent, EV_KEY, EV_SYN, KEY_A, KEY_B, SYN_REPORT};
use crate::drivers::input::evdev::{EvdevClient, EvdevDevice, EVENT_QUEUE_SIZE, SYN_DROPPED};
use crate::fs::dev_t::DevNo;
use super::{test_fail, test_group_start, test_pass};

/// A file that reads after every push: what the node got, and what the
/// file read of it.
struct InTime<'a> {
    node: &'a EvdevDevice,
    file: Arc<EvdevClient>,
    pushed: Vec<Ev>,
    read: Vec<InputEvent>,
}

impl<'a> InTime<'a> {
    /// Push the events to the node and return what the file read of them.
    fn push(&mut self, usec: u64, events: &[Ev]) -> Vec<InputEvent> {
        self.push_kept(usec, events, events)
    }

    /// Push `events` to the node, of which the node keeps `kept` (a
    /// SYN_REPORT that closes no event is dropped), and return what the
    /// file read.
    fn push_kept(&mut self, usec: u64, events: &[Ev], kept: &[Ev]) -> Vec<InputEvent> {
        push(self.node, usec, events);
        self.pushed.extend_from_slice(kept);
        let got = take(&self.file);
        self.read.extend(got.iter().copied());
        got
    }
}

/// (type, code, value)
type Ev = (u16, u16, i32);

const DROPPED: Ev = (EV_SYN, SYN_DROPPED, 0);
const SYN: Ev = (EV_SYN, SYN_REPORT, 0);

/// Open a file description on the node and leave it attached.
fn open(node: &EvdevDevice, file_id: u64) -> Arc<EvdevClient> {
    let client = Arc::new(EvdevClient::new(DevNo::new(13, 64), file_id));
    node.attach_client(client.clone());
    client
}

/// Push the events to the node in order, stamped with `usec` as their
/// arrival time.
fn push(node: &EvdevDevice, usec: u64, events: &[Ev]) {
    for &(type_, code, value) in events {
        node.push_event(InputEvent {
            tv_usec: usec,
            type_,
            code,
            value,
            ..InputEvent::default()
        });
    }
}

/// What a read of the file takes: every event of the complete packets.
fn take(client: &EvdevClient) -> Vec<InputEvent> {
    let mut queued = Vec::new();
    while let Some(event) = client.take_event() {
        queued.push(event);
    }
    queued
}

fn evs(events: &[InputEvent]) -> Vec<Ev> {
    events
        .iter()
        .map(|e| (e.type_, e.code, e.value))
        .collect()
}

fn check(name: &str, got: &[InputEvent], expected: &[Ev]) {
    if evs(got) == expected {
        test_pass(name);
    } else {
        test_fail(name, &format!("queued {:?}, expected {:?}", evs(got), expected));
    }
}

fn check_is(name: &str, holds: bool) {
    if holds {
        test_pass(name);
    } else {
        test_fail(name, "assertion failed");
    }
}

/// One packet: KEY_A down when `down`, up otherwise.
fn key_a(down: bool) -> [Ev; 2] {
    [(EV_KEY, KEY_A, i32::from(down)), SYN]
}

/// One packet: KEY_B carrying `value`.
fn packet(value: i32) -> [Ev; 2] {
    [(EV_KEY, KEY_B, value), SYN]
}

/// `count` events without a SYN_REPORT: KEY_B carrying the event's
/// number, so that a test can tell them apart.
fn bare(count: u64) -> Vec<Ev> {
    (1..=count).map(|n| (EV_KEY, KEY_B, n as i32)).collect()
}

pub fn test_evdev_clients() {
    test_group_start("evdev client queues");
    crate::drivers::input::evdev::init_touch_twin_for_tests();
    let node = EvdevDevice::new(b"test keys", false);

    // The display manager's X server and the daemon watching the power
    // keys: both open the keyboard node, and each one reads every packet.
    let mut in_time = InTime {
        node: &node,
        file: open(&node, 1),
        pushed: Vec::new(),
        read: Vec::new(),
    };
    let daemon = open(&node, 2);
    let both = [key_a(true), key_a(false)].concat();
    check("a second open file does not take the events of the first", &in_time.push(10, &both), &both);
    check("every open file is queued every event", &take(&daemon), &both);

    // The registry used to hold four file ids.
    let files: Vec<Arc<EvdevClient>> = (3..=9).map(|id| open(&node, id)).collect();
    let before = in_time.push(20, &key_a(true));
    for (id, file) in (3..=9).zip(&files) {
        check(&format!("open file {} is queued the event", id), &take(file), &key_a(true));
    }
    take(&daemon);
    check("the files opened before are queued it too", &before, &key_a(true));

    // A read and a poll see packets only once they are complete.
    let unclosed = [(EV_KEY, KEY_A, 1)];
    check("the events of an unfinished packet are not readable", &in_time.push(30, &unclosed), &[]);
    check_is("an unfinished packet does not make the file readable", !in_time.file.has_packet());
    check("the packet is readable once its SYN_REPORT is in", &in_time.push(31, &[SYN]), &key_a(true));

    // Two SYN_REPORTs in a row: the second one closes an empty packet.
    let mut twice = key_a(true).to_vec();
    twice.push(SYN);
    check(
        "a SYN_REPORT that closes no event is not queued",
        &in_time.push_kept(40, &twice, &key_a(true)),
        &key_a(true),
    );

    // The ring holds one event less than its size (in the reference the
    // head meets the tail in the last slot). The rings below overflow on
    // packets that never close: no file can read those, so this node has
    // no file that reads in time.
    let busy = EvdevDevice::new(b"test keys, unread", false);
    let held = (EVENT_QUEUE_SIZE - 1) as usize;
    let newest = (EV_KEY, KEY_B, (held + 1) as i32);

    // A reader that does not read, and the event that overflows its ring
    // does not close a packet: what it did not read is gone, SYN_DROPPED
    // is there for it with the time of that event, and nothing is
    // readable until the packet closes.
    let slow = open(&busy, 10);
    push(&busy, 50, &bare(held as u64));
    check_is("a ring of unfinished events is not readable", !slow.has_packet());
    push(&busy, 51, &[newest]);
    check("an overflowed ring shows nothing before its packet closes", &take(&slow), &[]);
    push(&busy, 52, &[SYN]);
    let got = take(&slow);
    check_is(
        "SYN_DROPPED carries the time of the event that overflowed the ring",
        matches!(&got[..], [d, e, _] if d.code == SYN_DROPPED && d.tv_usec == 51 && e.tv_usec == 51),
    );
    check("an overflowed ring holds SYN_DROPPED and the newest event", &got, &[DROPPED, newest, SYN]);

    // The event that overflows the ring is itself a SYN_REPORT: SYN_DROPPED
    // and it are a packet, readable at once.
    let later = open(&busy, 11);
    let mut lead: Vec<Ev> = (1..=30).flat_map(packet).collect();
    lead.extend(bare(3));
    push(&busy, 60, &lead);
    check_is("a ring of complete packets is readable", later.has_packet());
    push(&busy, 61, &[SYN]);
    check(
        "a SYN_REPORT that overflows the ring is readable with SYN_DROPPED",
        &take(&later),
        &[DROPPED, SYN],
    );
    // `slow` overflowed the same way.
    check("a second ring overflows on the same SYN_REPORT", &take(&slow), &[DROPPED, SYN]);

    // A file that does not read while forty packets arrive: its ring
    // overflows and keeps the rest. A file that reads after each packet
    // on the same node sees every event, in order, and no SYN_DROPPED.
    let fallen = open(&node, 13);
    let forty: Vec<Ev> = (1..=40).flat_map(packet).collect();
    let mut got: Vec<InputEvent> = Vec::new();
    for n in 1..=40 {
        got.extend(in_time.push(70, &packet(n)));
    }
    check("forty packets reach the file that reads in time", &got, &forty);
    let mut rest: Vec<Ev> = Vec::from([DROPPED, SYN]);
    rest.extend((33..=40).flat_map(packet));
    check("the ring of the file that did not read holds SYN_DROPPED and the rest", &take(&fallen), &rest);
    check(
        "a file that reads in time sees every event the node got, in order",
        &in_time.read,
        &in_time.pushed,
    );

    // A closed file is queued nothing more.
    let gone = open(&node, 12);
    in_time.push(80, &key_a(true));
    node.detach_client(12);
    in_time.push(81, &key_a(false));
    check("a closed file is queued nothing after its close", &take(&gone), &key_a(true));
}
