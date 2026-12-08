//! sysfs paths resolve the same way for the kernel and for user space.
//!
//! A relative symlink target is resolved against the directory that
//! holds the link. User space does this component by component
//! (realpath(3) calls readlink(2) on every prefix and pops `..` off the
//! path it has built so far); the kernel's own walk answers `..` at the
//! filesystem root by staying there. A target with one `..` too many
//! resolves in the kernel and nowhere else: stat(2) through the link
//! succeeds, realpath(3) of the same path answers ENOENT.
//!
//! That was the shape of 2026-12-08: /sys/devices/virtual was the link
//! `../../class`, two levels up from /sys/devices, which is /class. The
//! input devices of the OH image sit behind it (/sys/dev/char/13:64 ->
//! ../../devices/virtual/input/input0/event0); the image's input
//! service resolves that link with realpath(3) before it opens an event
//! node, got ENOENT, and no event node was ever opened.
//!
//! This test does what user space does, on the sysfs tree: every link
//! is followed with `..` popped lexically, and a path that leaves the
//! tree is a failure. It also pins the layout of an input device: the
//! directories under /sys/devices/virtual, the links in
//! /sys/class/input and /sys/dev/char.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use crate::fs::sysfs::{lookup_path, sysfs_root, KObject, NodeKind};
use super::{test_fail, test_group_start, test_pass, test_skip};

const NAME_LINKS: &str = "every sysfs link resolves from the directory that holds it";
const NAME_VIRTUAL_DIR: &str = "/sys/devices/virtual is a directory";
const NAME_EVENT_DIR: &str = "an event node is a directory under /sys/devices/virtual";
const NAME_CLASS_LINKS: &str = "/sys/class/input links to the device directories";
const NAME_DEV_LINK: &str = "the /sys/dev/char link names the event node directory";

/// Resolve `path` (relative to the sysfs root) the way user space does:
/// component by component, each link replaced by its target and `..`
/// popped off what is built so far. Returns the resulting path relative
/// to the sysfs root, or None when a component is missing or `..`
/// leaves the filesystem.
fn resolve_like_user_space(path: &str) -> Option<String> {
    let root = sysfs_root()?;
    // The components still to walk, next one last; a link pushes its
    // target in front of them.
    let mut pending: Vec<String> =
        path.split('/').filter(|s| !s.is_empty()).map(String::from).collect();
    pending.reverse();
    let mut done: Vec<String> = Vec::new();
    let mut hops = 0usize;
    while let Some(name) = pending.pop() {
        match name.as_str() {
            "." => continue,
            ".." => {
                done.pop()?;
                continue;
            }
            _ => {}
        }
        let dir: Arc<KObject> = if done.is_empty() {
            root.clone()
        } else {
            lookup_path(&done.join("/"))?
        };
        let child = dir.find_child(name.as_bytes())?;
        if let NodeKind::Link(ref target) = child.kind {
            hops += 1;
            if hops > 64 {
                return None;
            }
            let mut inserted: Vec<String> =
                target.split('/').filter(|s| !s.is_empty()).map(String::from).collect();
            inserted.reverse();
            pending.extend(inserted);
        } else {
            done.push(name);
        }
    }
    Some(done.join("/"))
}

/// Every link below `dir`, as (path relative to the sysfs root, target).
fn collect_links(dir: &Arc<KObject>, prefix: &str, out: &mut Vec<(String, String)>) {
    let children: Vec<(String, Arc<KObject>)> = dir
        .children
        .lock()
        .iter()
        .map(|(name, child)| (name.clone(), child.clone()))
        .collect();
    for (name, child) in children {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{}/{}", prefix, name)
        };
        match child.kind {
            NodeKind::Link(ref target) => out.push((path, target.clone())),
            NodeKind::Directory => collect_links(&child, &path, out),
        }
    }
}

/// lstat(2) through the VFS: whether the path is a directory, is a
/// link, or does not resolve.
#[derive(PartialEq, Eq, Debug)]
enum Kind {
    Directory,
    Link,
    Missing,
}

fn kind_of(path: &str) -> Kind {
    match crate::fs::vfs::path_lookup(path, crate::fs::vfs::LOOKUP_NOFOLLOW) {
        Ok(vpath) => match vpath.inode {
            Some(inode) if inode.mode.is_symlink() => Kind::Link,
            Some(inode) if inode.mode.is_directory() => Kind::Directory,
            _ => Kind::Missing,
        },
        Err(_) => Kind::Missing,
    }
}

/// readlink(2) through the VFS.
fn read_link(path: &str) -> Result<String, i32> {
    let vpath = crate::fs::vfs::path_lookup(path, crate::fs::vfs::LOOKUP_NOFOLLOW)
        .map_err(|e| e as i32)?;
    let inode = vpath
        .inode
        .ok_or(crate::errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    let mut buf = alloc::vec![0u8; 4096];
    let n = inode.op_readlink(&mut buf);
    if n < 0 {
        return Err(n as i32);
    }
    String::from_utf8(buf[..n as usize].to_vec())
        .map_err(|_| crate::errno::Errno::InvalidArgument.as_neg_i32())
}

pub fn test_sysfs_links_resolve_from_their_directory() {
    test_group_start("sysfs links");

    let Some(root) = sysfs_root() else {
        test_skip(NAME_LINKS, "sysfs is not initialized");
        return;
    };
    let mut links: Vec<(String, String)> = Vec::new();
    collect_links(&root, "", &mut links);
    if links.is_empty() {
        test_fail(NAME_LINKS, "the sysfs tree has no link");
    } else {
        let broken: Vec<String> = links
            .iter()
            .filter(|(path, _)| resolve_like_user_space(path).is_none())
            .map(|(path, target)| format!("/sys/{} -> {}", path, target))
            .collect();
        if broken.is_empty() {
            test_pass(NAME_LINKS);
        } else {
            let shown = broken.len().min(8);
            test_fail(
                NAME_LINKS,
                &format!(
                    "{} of {} links leave the filesystem: {}",
                    broken.len(),
                    links.len(),
                    broken[..shown].join("; ")
                ),
            );
        }
    }

    // The layout of one input device, seen through the VFS. The
    // keyboard is the first registered pair (input0/event0).
    let kbd = crate::fs::dev_t::DEV_EVDEV_KEYBOARD;
    let dev_link = format!("/sys/dev/char/{}:{}", kbd.major, kbd.minor);
    let target = match read_link(&dev_link) {
        Ok(t) => t,
        Err(e) => {
            for name in [NAME_VIRTUAL_DIR, NAME_EVENT_DIR, NAME_CLASS_LINKS, NAME_DEV_LINK] {
                test_skip(name, &format!("no input event node behind {} ({})", dev_link, e));
            }
            return;
        }
    };
    let event_dir = format!(
        "/sys/{}",
        resolve_like_user_space(&dev_link["/sys/".len()..])
            .unwrap_or_default()
    );
    let input_dir = match event_dir.rfind('/') {
        Some(pos) => String::from(&event_dir[..pos]),
        None => String::new(),
    };

    match kind_of("/sys/devices/virtual") {
        Kind::Directory => test_pass(NAME_VIRTUAL_DIR),
        Kind::Link => {
            let t = read_link("/sys/devices/virtual").unwrap_or_default();
            test_fail(
                NAME_VIRTUAL_DIR,
                &format!("it is a link to '{}': two levels up from /sys/devices is the root directory", t),
            )
        }
        Kind::Missing => test_fail(NAME_VIRTUAL_DIR, "it does not resolve"),
    }

    match kind_of(&event_dir) {
        Kind::Directory if event_dir.starts_with("/sys/devices/virtual/input/") => {
            test_pass(NAME_EVENT_DIR)
        }
        Kind::Directory => test_fail(
            NAME_EVENT_DIR,
            &format!("{} resolves to {} (the sysfs root counts as no device)", dev_link, event_dir),
        ),
        Kind::Link => test_fail(NAME_EVENT_DIR, &format!("{} is a link", event_dir)),
        Kind::Missing => test_fail(NAME_EVENT_DIR, &format!("{} does not resolve", event_dir)),
    }

    // The directories themselves are not links: readlink answers EINVAL.
    let not_a_link = read_link(&event_dir) == Err(crate::errno::Errno::InvalidArgument.as_neg_i32())
        && read_link(&input_dir) == Err(crate::errno::Errno::InvalidArgument.as_neg_i32());

    let event_name = &event_dir[event_dir.rfind('/').map_or(0, |p| p + 1)..];
    let class_event = match read_link(&format!("/sys/class/input/{}", event_name)) {
        Ok(t) => t == target,
        Err(_) => false,
    };
    let input_name = &input_dir[input_dir.rfind('/').map_or(0, |p| p + 1)..];
    let class_input = match read_link(&format!("/sys/class/input/{}", input_name)) {
        Ok(t) => {
            t == format!("../../devices/virtual/input/{}", input_name)
                && kind_of(&format!("/sys/class/input/{}", input_name)) == Kind::Link
        }
        Err(_) => false,
    };
    let subsystem = read_link(&format!("{}/subsystem", input_dir))
        .map(|t| t.matches("../").count())
        .unwrap_or(0);
    if class_event && class_input && not_a_link && subsystem == 4 {
        test_pass(NAME_CLASS_LINKS);
    } else {
        test_fail(
            NAME_CLASS_LINKS,
            &format!(
                "event link {} / input link {} / directories not links {} / subsystem ups {} (4)",
                class_event, class_input, not_a_link, subsystem
            ),
        );
    }

    let expected = format!("devices/virtual/input/{}/{}", input_name, event_name);
    if target == format!("../../{}", expected)
        && event_dir == format!("/sys/{}", expected)
        && event_dir.starts_with("/sys/devices/virtual/input/")
    {
        test_pass(NAME_DEV_LINK);
    } else {
        test_fail(
            NAME_DEV_LINK,
            &format!("{} -> {} resolves to {}", dev_link, target, event_dir),
        );
    }
}
