//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The uid and gid maps of a user namespace (tests/userns_map.rs).
//!
//! Until 2026-12-09 procfs had no /proc/[pid]/uid_map, gid_map and
//! setgroups. The service manager sets `PrivateUsers=yes` up through them
//! — a forked child of the service writes "deny" to the setgroups file of
//! the service's process, then its gid map and its uid map — so every
//! service with the option (upower, colord) failed to start with
//! 217/USER, and the greeter's session ended for it.
//!
//! The checks are the reference's (kernel/user_namespace.c): what
//! map_write accepts and in which order it refuses, who may write a map
//! (new_idmap_permitted, verify_root_map, cap_capable), the setgroups
//! file, and how a map is shown. Namespaces and credential views are
//! built here; no task changes its state.

use alloc::sync::Arc;

use super::test_group_start;
use crate::process::idmap::{
    may_setgroups, new_idmap_permitted, ns_capable, parse_map, show_map, show_setgroups,
    write_map, write_setgroups, CredView, IdKind, IdMap, MAX_EXTENTS,
};
use crate::process::ns::{init_user_ns, UserNamespace};
use crate::security::{CAP_SETFCAP, CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN, CAP_VALID_MASK};

const EPERM: i32 = -1;
const EINVAL: i32 = -22;

/// Every valid capability.
const FULL: u64 = CAP_VALID_MASK;

/// A task with the effective uid `uid` and the capabilities `caps`, in
/// the namespace `ns`.
fn view(ns: &Arc<UserNamespace>, uid: u32, caps: u64) -> CredView {
    CredView {
        euid: uid,
        egid: uid,
        user_ns: ns.clone(),
        cap_effective: caps,
    }
}

/// Root in the initial namespace.
fn root() -> CredView {
    view(&init_user_ns(), 0, FULL)
}

/// A child of the initial namespace, made by a task with the effective
/// uid `owner`.
fn child(owner: u32, parent_could_setfcap: bool) -> Arc<UserNamespace> {
    Arc::new(UserNamespace::new(
        Some(init_user_ns()),
        owner,
        owner,
        parent_could_setfcap,
    ))
}

fn map_is(ns: &Arc<UserNamespace>, kind: IdKind, text: &str) -> bool {
    show_map(ns, kind, &init_user_ns()) == text
}

/// The service manager's sequence on a namespace made by root: deny
/// setgroups, then the gid map, then the uid map.
fn service_manager_setup() {
    let r = root();
    let ns = child(0, true);

    // --- nothing written yet ---
    crate::test_assert!(map_is(&ns, IdKind::Uid, ""), "a new namespace has no uid map");
    crate::test_assert!(map_is(&ns, IdKind::Gid, ""), "a new namespace has no gid map");
    crate::test_assert_eq!(show_setgroups(&ns), "allow\n", "setgroups is allowed until it is denied");
    crate::test_assert!(!may_setgroups(&ns), "setgroups(2) is refused until the gid map exists");

    // --- setgroups: deny ---
    crate::test_assert_eq!(write_setgroups(&ns, b"deny\n", 0), Ok(5), "setgroups takes \"deny\"");
    crate::test_assert_eq!(show_setgroups(&ns), "deny\n", "the setgroups file shows deny");
    crate::test_assert_eq!(write_setgroups(&ns, b"allow\n", 0), Err(EPERM), "a denied namespace does not take \"allow\" again");

    // --- gid map ---
    crate::test_assert_eq!(write_map(&ns, IdKind::Gid, &r, &r, b"0 0 1", 0), Ok(5), "root writes the gid map of the child");
    crate::test_assert!(
        map_is(&ns, IdKind::Gid, "         0          0          1\n"),
        "the gid map shows one extent, ten columns each"
    );
    crate::test_assert_eq!(
        write_map(&ns, IdKind::Gid, &r, &r, b"1000 1000 1", 0),
        Err(EPERM),
        "a map is written once"
    );
    crate::test_assert!(!may_setgroups(&ns), "a gid map alone does not bring setgroups back");
    crate::test_assert_eq!(
        write_setgroups(&ns, b"allow\n", 0),
        Err(EPERM),
        "setgroups stays denied with the gid map in place"
    );

    // --- uid map ---
    crate::test_assert_eq!(
        write_map(&ns, IdKind::Uid, &r, &r, b"0 0 1\n1000 1000 1", 0),
        Ok(17),
        "root writes two extents of the uid map in one write"
    );
    crate::test_assert!(
        map_is(
            &ns,
            IdKind::Uid,
            "         0          0          1\n      1000       1000          1\n"
        ),
        "the uid map shows both extents in the order written"
    );

    // --- the same without the deny: setgroups follows the gid map ---
    let plain = child(0, true);
    crate::test_assert_eq!(write_map(&plain, IdKind::Gid, &r, &r, b"0 0 1", 0), Ok(5), "the gid map of a second child");
    crate::test_assert!(may_setgroups(&plain), "setgroups(2) is allowed with a gid map and no deny");
    crate::test_assert_eq!(
        write_setgroups(&plain, b"deny\n", 0),
        Err(EPERM),
        "\"deny\" cannot come after the gid map"
    );
}

/// Who may not write a map, and what a write may not contain; the
/// refusals come in the reference's order.
fn refusals() {
    let r = root();
    let fresh = || child(0, true);

    // --- the file is written from the namespace itself or from its parent ---
    let sibling = child(0, true);
    let outsider = view(&sibling, 0, FULL);
    crate::test_assert_eq!(
        write_map(&fresh(), IdKind::Uid, &outsider, &r, b"0 0 1", 0),
        Err(EPERM),
        "a file opened from a sibling namespace writes nothing"
    );

    // --- the initial namespace's maps are fixed ---
    let init = init_user_ns();
    crate::test_assert_eq!(write_map(&init, IdKind::Uid, &r, &r, b"0 0 1", 0), Err(EPERM), "the initial uid map is not writable");
    crate::test_assert_eq!(write_map(&init, IdKind::Gid, &r, &r, b"0 0 1", 0), Err(EPERM), "the initial gid map is not writable");
    crate::test_assert_eq!(write_setgroups(&init, b"deny\n", 0), Err(EPERM), "setgroups of the initial namespace cannot be denied");

    // --- only a write smaller than a page, at the beginning of the file ---
    crate::test_assert_eq!(write_map(&fresh(), IdKind::Uid, &r, &r, b"0 0 1", 1), Err(EINVAL), "a write at an offset is EINVAL");
    let page = [b' '; 4096];
    crate::test_assert_eq!(write_map(&fresh(), IdKind::Uid, &r, &r, &page, 0), Err(EINVAL), "a write of a page or more is EINVAL");

    // --- the content ---
    for (text, name) in [
        ("", "an empty write"),
        ("0 0", "two numbers on a line"),
        ("0 0 0", "a count of zero"),
        ("0 4294967294 2", "a range that wraps"),
        ("4294967295 0 1", "(uid_t)-1 as the first id"),
        ("0 4294967295 1", "(uid_t)-1 as the lower id"),
        ("0 0 1x", "a letter after the count"),
        ("0 0 1 x", "junk after the count"),
        ("0 0 1\n\n", "an empty line"),
        ("0 0 5\n3 8 2", "an upper range that meets the one before"),
        ("0 0 5\n20 3 2", "a lower range that meets the one before"),
    ] {
        let ns = fresh();
        crate::test_assert_eq!(
            write_map(&ns, IdKind::Uid, &r, &r, text.as_bytes(), 0),
            Err(EINVAL),
            &alloc::format!("{} is EINVAL, and leaves no map", name)
        );
        crate::test_assert!(map_is(&ns, IdKind::Uid, ""), &alloc::format!("{}: the map is still empty", name));
    }
    crate::test_assert_eq!(
        write_map(&fresh(), IdKind::Uid, &r, &r, b"  0\t 0  1  \n", 0),
        Ok(12),
        "spaces around the numbers and a final newline are fine"
    );

    // --- a nested namespace: the lower ids have to be mapped in its parent,
    // and the file is written from that parent, not from the grandparent ---
    let parent = child(0, true);
    crate::test_assert!(write_map(&parent, IdKind::Uid, &r, &r, b"0 10 5", 0).is_ok(), "the parent maps 0..4 to 10..14");
    let nested = Arc::new(UserNamespace::new(Some(parent.clone()), 0, 0, true));
    // Root inside the parent namespace: every capability there.
    let in_parent = view(&parent, 0, FULL);
    crate::test_assert_eq!(
        write_map(&nested, IdKind::Uid, &r, &r, b"0 2 3", 0),
        Err(EPERM),
        "the map of a nested namespace is not written from the grandparent's"
    );
    crate::test_assert_eq!(
        write_map(&nested, IdKind::Uid, &in_parent, &in_parent, b"0 7 1", 0),
        Err(EPERM),
        "a lower id the parent does not map is EPERM"
    );
    crate::test_assert_eq!(
        write_map(&nested, IdKind::Uid, &in_parent, &in_parent, b"0 0 6", 0),
        Err(EPERM),
        "a range that leaves the parent's extent is EPERM"
    );
    crate::test_assert_eq!(write_map(&nested, IdKind::Uid, &in_parent, &in_parent, b"0 2 3", 0), Ok(5), "a range inside the parent's extent is taken");
    crate::test_assert!(
        map_is(&nested, IdKind::Uid, "         0         12          3\n"),
        "the lower ids are stored in the initial namespace's ids"
    );
    crate::test_assert!(
        show_map(&nested, IdKind::Uid, &parent) == "         0          2          3\n",
        "a reader in the parent's namespace sees them in its own ids"
    );
    crate::test_assert!(
        show_map(&nested, IdKind::Uid, &nested) == "         0          2          3\n",
        "a reader in the namespace itself sees them in the parent's ids"
    );
    let partial = child(0, true);
    crate::test_assert!(write_map(&partial, IdKind::Uid, &r, &r, b"0 0 1", 0).is_ok(), "a reader that maps uid 0 only");
    crate::test_assert!(
        show_map(&nested, IdKind::Uid, &partial) == "         0      65534          3\n",
        "a reader without a mapping for a lower id sees the overflow id"
    );
}

/// cap_capable for the namespaces built here: the owner of a child holds
/// every capability in it, a capability of the parent covers it, and a
/// task of another namespace has none there.
fn capabilities() {
    let init = init_user_ns();
    let own = child(1000, false);
    let other = child(1001, false);
    let user = view(&init, 1000, 0);
    let root = root();
    crate::test_assert!(ns_capable(&root, &own, CAP_SYS_ADMIN), "root of the initial namespace has CAP_SYS_ADMIN in a child");
    crate::test_assert!(ns_capable(&user, &own, CAP_SYS_ADMIN), "the owner of a namespace has every capability in it");
    crate::test_assert!(!ns_capable(&user, &other, CAP_SYS_ADMIN), "a task without capabilities has none in a namespace another task made");
    crate::test_assert!(!ns_capable(&root, &init, 63), "an invalid capability bit is never held");
}

/// new_idmap_permitted alone: the rule for a task that has capabilities
/// in the new namespace only (what the reference gives it there), as an
/// unprivileged user mapping itself.
fn unprivileged_mapping() {
    let ns = child(1000, false);
    // Inside the namespace, with every capability there and none outside.
    let self_view = view(&ns, 1000, FULL);
    let one = |lower: u32| alloc::vec![crate::process::idmap::IdExtent { first: 0, lower_first: lower, count: 1 }];

    crate::test_assert!(new_idmap_permitted(&ns, IdKind::Uid, &self_view, &self_view, &one(1000)), "the owner may map its own uid to one id");
    crate::test_assert!(!new_idmap_permitted(&ns, IdKind::Uid, &self_view, &self_view, &one(1001)), "and not another task's uid");
    crate::test_assert!(!new_idmap_permitted(&ns, IdKind::Uid, &self_view, &self_view, &one(0)), "and not the parent's uid 0: the parent could not set file capabilities");
    crate::test_assert!(
        !new_idmap_permitted(&ns, IdKind::Gid, &self_view, &self_view, &one(1000)),
        "the gid map needs setgroups denied first"
    );
    crate::test_assert!(write_setgroups(&ns, b"deny", 0).is_ok(), "deny");
    crate::test_assert!(new_idmap_permitted(&ns, IdKind::Gid, &self_view, &self_view, &one(1000)), "then the owner may map its own gid");

    let root_in_init = root();
    crate::test_assert!(
        !new_idmap_permitted(&ns, IdKind::Uid, &self_view, &root_in_init, &one(0)),
        "a different writer does not lend its capabilities to the file"
    );
    crate::test_assert!(
        !new_idmap_permitted(&ns, IdKind::Uid, &root_in_init, &self_view, &one(0)),
        "and the opener's alone do not do either"
    );
    crate::test_assert!(
        new_idmap_permitted(&ns, IdKind::Uid, &root_in_init, &root_in_init, &one(0)),
        "root opening and writing may map the parent's uid 0"
    );
    let made_by_user = child(1000, false);
    let with_setuid = view(&init_user_ns(), 0, 1 << CAP_SETUID);
    let two = parse_map(b"0 0 1\n1000 1000 1").unwrap_or_default();
    crate::test_assert!(
        !new_idmap_permitted(&made_by_user, IdKind::Uid, &with_setuid, &with_setuid, &two),
        "mapping the parent's uid 0 needs CAP_SETFCAP as well"
    );
    crate::test_assert!(
        !new_idmap_permitted(&made_by_user, IdKind::Gid, &with_setuid, &with_setuid, &one(0)),
        "the gid map needs CAP_SETGID, not CAP_SETUID"
    );
    let with_setgid = view(&init_user_ns(), 0, 1 << CAP_SETGID);
    crate::test_assert!(
        new_idmap_permitted(&made_by_user, IdKind::Gid, &with_setgid, &with_setgid, &one(0)),
        "CAP_SETGID in the parent is enough for the gid map"
    );
    let with_setfcap = view(&init_user_ns(), 0, (1 << CAP_SETUID) | (1 << CAP_SETFCAP));
    crate::test_assert!(
        new_idmap_permitted(&made_by_user, IdKind::Uid, &with_setfcap, &with_setfcap, &two),
        "CAP_SETUID and CAP_SETFCAP in the parent are enough for uid 0"
    );
}

/// The parse half alone, and the map lookups.
fn parsing_and_lookup() {
    let extent = |first: u32, lower: u32, count: u32| crate::process::idmap::IdExtent { first, lower_first: lower, count };
    crate::test_assert_eq!(parse_map(b"0 1000 1"), Ok(alloc::vec![extent(0, 1000, 1)]), "one line is one extent");
    crate::test_assert_eq!(parse_map(b"0 1000 1\n5 2000 10\n"), Ok(alloc::vec![extent(0, 1000, 1), extent(5, 2000, 10)]), "lines in order, a final newline ends the last");
    crate::test_assert_eq!(parse_map(b"0 0 4294967295"), Ok(alloc::vec![extent(0, 0, u32::MAX)]), "the largest range does not wrap");
    crate::test_assert_eq!(parse_map(b"0 0 4294967296"), Err(EINVAL), "a count past 32 bits wraps to zero");

    // The most extents one write may hold.
    let mut many = alloc::string::String::new();
    for i in 0..MAX_EXTENTS {
        many.push_str(&alloc::format!("{} {} 1\n", i, i));
    }
    crate::test_assert_eq!(parse_map(many.as_bytes()).map(|e| e.len()), Ok(MAX_EXTENTS), "340 extents are taken");
    many.push_str("1000 1000 1\n");
    crate::test_assert_eq!(parse_map(many.as_bytes()), Err(EINVAL), "the 341st is one too many");

    let full = IdMap::full();
    crate::test_assert_eq!(full.down(1000), Some(1000), "the initial map maps an id to itself");
    crate::test_assert_eq!(full.down(u32::MAX), None, "and (uid_t)-1 to nothing");
    crate::test_assert_eq!(full.up(1000), Some(1000), "the other way round too");
    crate::test_assert_eq!(full.down_range(10, 5), Some(10), "a range of the initial map");
    let map = IdMap {
        extents: alloc::vec![extent(100, 200, 10)],
    };
    crate::test_assert_eq!(map.down(105), Some(205), "map_id_down");
    crate::test_assert_eq!(map.down(110), None, "past the extent there is no mapping");
    crate::test_assert_eq!(map.up(209), Some(109), "map_id_up");
    crate::test_assert_eq!(map.up(210), None, "past the extent there is no mapping either way");
    crate::test_assert_eq!(map.down_range(104, 6), Some(204), "a range inside the extent");
    crate::test_assert_eq!(map.down_range(104, 7), None, "one that leaves it");
    crate::test_assert_eq!(map.up_munged(210), 65534, "from_kuid_munged answers the overflow id");
}

/// How a map is shown: in the order written up to five extents, sorted
/// by their lower id beyond.
fn display() {
    let r = root();
    let ns = child(0, true);
    let six = b"10 50 1\n0 40 1\n5 30 1\n3 20 1\n4 10 1\n1 0 1";
    crate::test_assert_eq!(write_map(&ns, IdKind::Uid, &r, &r, six, 0), Ok(41), "six extents in one write");
    crate::test_assert_eq!(
        show_map(&ns, IdKind::Uid, &init_user_ns()),
        "         1          0          1\n\
         \x20        4         10          1\n\
         \x20        3         20          1\n\
         \x20        5         30          1\n\
         \x20        0         40          1\n\
         \x20       10         50          1\n",
        "more than five extents come sorted by their lower id"
    );
    let five = b"10 50 1\n0 40 1\n5 30 1\n3 20 1\n4 10 1";
    let ns = child(0, true);
    crate::test_assert_eq!(write_map(&ns, IdKind::Uid, &r, &r, five, 0), Ok(35), "five extents in one write");
    crate::test_assert!(
        show_map(&ns, IdKind::Uid, &init_user_ns()).starts_with("        10         50          1\n"),
        "up to five extents come in the order written"
    );
    crate::test_assert!(
        show_map(&init_user_ns(), IdKind::Uid, &init_user_ns()) == "         0          0 4294967295\n",
        "the initial map is every id to itself"
    );
}

/// The setgroups file's own refusals.
fn setgroups_file() {
    for (text, name) in [
        ("allowx", "a longer word"),
        ("deny x", "junk after the word"),
        ("", "nothing"),
    ] {
        crate::test_assert_eq!(write_setgroups(&child(0, true), text.as_bytes(), 0), Err(EINVAL), name);
    }
    crate::test_assert_eq!(write_setgroups(&child(0, true), b"deny", 1), Err(EINVAL), "a write at an offset is EINVAL");
    crate::test_assert_eq!(write_setgroups(&child(0, true), b"deny   ", 0), Ok(7), "seven bytes are the most");
    crate::test_assert_eq!(write_setgroups(&child(0, true), b"deny    ", 0), Err(EINVAL), "eight are one too many");
    let ns = child(0, true);
    crate::test_assert_eq!(write_setgroups(&ns, b"allow\n", 0), Ok(6), "allow while it is allowed changes nothing");
    crate::test_assert_eq!(show_setgroups(&ns), "allow\n", "still allowed");
}

pub fn test_userns_map() {
    test_group_start("proc: the uid and gid maps of a user namespace");

    service_manager_setup();
    refusals();
    capabilities();
    unprivileged_mapping();
    parsing_and_lookup();
    display();
    setgroups_file();
}
