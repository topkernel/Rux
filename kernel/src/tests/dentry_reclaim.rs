//! Dentries and inodes come back when nothing uses them (tests/dentry_reclaim.rs).
//!
//! The reference kernel keeps a dentry nobody references on a list and
//! frees it when memory is needed; the inode follows its dentry. Until
//! 2026-12-12 every dentry that a lookup made stayed in its parent's
//! child map for the life of the boot and kept its inode in the inode
//! cache, so a walk over a large tree grew the kernel heap without
//! bound (the stock OH boot ran out of heap during init's recursive
//! restorecon walk).
//!
//! The code under test: `shrink_unused_dentries` (the reclaim pass) and
//! `icache_release` (an inode leaves the cache when its last holder
//! outside the cache lets go). The lists run on a tmpfs mounted for the
//! test.
//!
//! The runner is the root task, so it may mount and create.

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::{test_fail, test_group_start, test_pass};
use crate::fs::dentry::{self, ChunkQueue, Dentry};
use alloc::string::String;
use crate::fs::file::{close_file_fd, FileFlags};
use crate::fs::vfs;
use crate::net::unix::{parse_sockaddr_un, UnixAddr};

const NAME: &str = "fs: dentries and inodes come back when nothing uses them";
const MP: &str = "/tmp/dentry-reclaim";
const DIRS: usize = 16;
const FILES: usize = 32;

/// The dentry of a path, or None with the error.
fn dentry_at(path: &str) -> Option<Arc<Dentry>> {
    vfs::path_lookup(path, vfs::LOOKUP_NOFOLLOW).ok()?.dentry
}

/// The inode number of a path, or 0.
fn ino_at(path: &str) -> u64 {
    match dentry_at(path) {
        Some(d) => d.get_inode().map(|i| i.ino).unwrap_or(0),
        None => 0,
    }
}

/// Create the tree: DIRS directories with FILES files each.
fn make_tree() -> Result<(), i32> {
    for d in 0..DIRS {
        vfs::vfs_mkdir(&format!("{}/d{}", MP, d), 0o755)?;
        for f in 0..FILES {
            let path = format!("{}/d{}/f{}", MP, d, f);
            match vfs::file_open(&path, FileFlags::O_CREAT | FileFlags::O_WRONLY, 0o644) {
                Ok(fd) => {
                    // SAFETY: the descriptor was just installed for this task.
                    unsafe {
                        close_file_fd(fd);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Three rounds of the reclaim pass. The first round only gives a
/// dentry that a file or a task held one more turn on the list (the
/// reference's second chance); a directory becomes a leaf only after its
/// files are gone.
fn reclaim_all() -> usize {
    let mut total = 0;
    let want = DIRS * FILES + DIRS;
    for _ in 0..3 {
        total += dentry::shrink_unused_dentries(want, 16 * want).0;
    }
    total
}

/// A sockaddr_un naming a filesystem path (family, then the path and its
/// NUL).
fn path_name(path: &str) -> UnixAddr {
    let mut raw = alloc::vec![0u8; 2 + path.len() + 1];
    raw[0] = 1; // AF_UNIX
    raw[2..2 + path.len()].copy_from_slice(path.as_bytes());
    parse_sockaddr_un(&raw).unwrap_or(UnixAddr { key: String::new() })
}

/// A stream socket bound (and listening) at `path`, the reclaim pass, a
/// connect to the path, the accept, and one byte sent: (the node was
/// there after the bind, its dentry left in the pass, the connect
/// succeeded, the byte's length as the accepted side's FIONREAD sees it,
/// what the pass said about the socket's dentry).
fn socket_across_reclaim(
    path: &str,
) -> (bool, bool, bool, Result<usize, i32>, String) {
    const VERDICTS: [&str; 10] = [
        "removed", "mount point", "no parent", "in use", "has children", "no lookup",
        "referenced", "no park room", "not in map", "bad name",
    ];
    use crate::net::unix::{
        unix_accept, unix_bind, unix_connect, unix_inq_len, unix_install_accepted, unix_listen,
        unix_send, unix_socket_create, unix_socket_from_fd,
    };
    const SOCK_STREAM: i32 = 1;
    let parent = dentry_at(MP);
    let has_node = |name: &str| {
        // (in a block: this lookup's Arc must not keep the dentry alive
        // into the pass below)
        parent
            .as_ref()
            .is_some_and(|p| p.lookup_child(name).is_some())
    };
    let leaf = path.rsplit('/').next().unwrap_or("");
    let lfd = match unix_socket_create(SOCK_STREAM, 0) {
        Ok(fd) => fd,
        Err(_) => return (false, false, false, Err(-22), String::new()),
    };
    let listener = unix_socket_from_fd(lfd);
    let name = path_name(path);
    let bound = listener
        .as_ref()
        .is_some_and(|s| unix_bind(s, &name).is_ok() && unix_listen(s, 4).is_ok())
        && has_node(leaf);
    // (in a block: this lookup's Arc must not keep the dentry alive)
    let holders = {
        parent
            .as_ref()
            .and_then(|p| p.lookup_child(leaf))
            .map(|d| Arc::strong_count(&d))
            .unwrap_or(0)
    };
    let verdicts_before = dentry::dentry_reclaim_verdicts();
    reclaim_all();
    let sock_left = !has_node(leaf);
    let said: Vec<String> = dentry::dentry_reclaim_verdicts()
        .iter()
        .zip(verdicts_before.iter())
        .enumerate()
        .filter(|(_, (a, b))| a != b)
        .map(|(i, (a, b))| format!("{} +{}", VERDICTS[i], a - b))
        .collect();
    let cfd = unix_socket_create(SOCK_STREAM, 0).unwrap_or(usize::MAX);
    let connected = listener.is_some()
        && unix_socket_from_fd(cfd).is_some_and(|c| unix_connect(&c, &name, true).is_ok());
    let queued = match listener
        .as_ref()
        .filter(|_| connected)
        .map(|s| unix_accept(s))
    {
        Some(Ok(child)) => {
            let afd = unix_install_accepted(&child, 0);
            let sent = unix_socket_from_fd(cfd).map(|c| {
                unix_send(
                    &c,
                    alloc::vec![7u8],
                    alloc::vec::Vec::new(),
                    None,
                    None,
                    true,
                    None,
                )
            });
            let len = unix_inq_len(&child);
            if let Ok(afd) = afd {
                // SAFETY: the descriptor was installed for this task above.
                unsafe {
                    close_file_fd(afd);
                }
            }
            match sent {
                Some(Ok(1)) => len,
                _ => Err(-5),
            }
        }
        Some(Err(e)) => Err(e),
        None => Err(-22),
    };
    for fd in [lfd, cfd] {
        if fd != usize::MAX {
            // SAFETY: the descriptors were installed for this task above.
            unsafe {
                close_file_fd(fd);
            }
        }
    }
    (
        bound,
        sock_left,
        connected,
        queued,
        format!(
            "{} holders before the pass; the pass: {}",
            holders,
            said.join(", ")
        ),
    )
}

/// Push onto the list's storage the way fs/dentry.rs does: a queue with
/// room takes the entry; one without leaves its lock, adds what it lacks
/// and looks again, so the push itself takes no memory. `held` keeps the
/// dentry alive so the weak entry stays valid.
fn chunked_push(
    q: &mut ChunkQueue<alloc::sync::Weak<Dentry>, 8>,
    held: &mut Vec<Arc<Dentry>>,
    name: &str,
) {
    let mut looks = 0;
    while q.free() < 1 {
        let (chunk, more) = q.missing();
        assert!(chunk || more, "a queue without room lacks something");
        let chunk =
            chunk.then(|| alloc::vec::Vec::from_iter((0..8).map(|_| None)).into_boxed_slice());
        let more = more.then(|| alloc::vec::Vec::with_capacity(q.capacity_hint() * 2 + 8));
        q.grow(chunk, more);
        looks += 1;
        assert!(looks < 4, "the queue did not gain room");
    }
    let d = Arc::new(Dentry::new(alloc::string::String::from(name)));
    q.push_back(Arc::downgrade(&d));
    held.push(d);
}

/// The name of the next entry, which is dropped.
fn chunked_pop(q: &mut ChunkQueue<alloc::sync::Weak<Dentry>, 8>) -> Option<String> {
    q.pop_front()?.upgrade().map(|d| d.get_name())
}

/// The reclaim list's storage: entries leave in the order they came,
/// across chunk boundaries and with pushes and pops interleaved, and
/// the room count the reserve relies on stays true.
fn chunked_queue_check() -> Result<&'static str, &'static str> {
    let mut q: ChunkQueue<alloc::sync::Weak<Dentry>, 8> = ChunkQueue::new();
    let mut held: Vec<Arc<Dentry>> = Vec::new();
    if q.len() != 0 || q.free() != 0 {
        return Err("a new queue has entries or room");
    }
    // The first version of the queue reported only the missing chunk
    // here and its push found no room.
    if q.missing() != (true, true) {
        return Err("a new queue does not lack a chunk and room for it alike");
    }
    let first: Vec<String> = (0..30).map(|i| format!("c{:02}", i)).collect();
    for name in &first {
        chunked_push(&mut q, &mut held, name);
    }
    if q.len() != 30 || q.free() != 2 {
        return Err("30 pushes did not give 30 entries and 2 free slots");
    }
    // Eight pops empty the first chunk; it becomes the spare. Ten
    // pushes fill the two slots left, take the spare, and fill it.
    for _ in 0..8 {
        if chunked_pop(&mut q).is_none() {
            return Err("a pop found nothing");
        }
    }
    if q.len() != 22 || q.free() != 10 {
        return Err("eight pops did not leave 22 entries and 10 free slots");
    }
    for i in 0..10 {
        chunked_push(&mut q, &mut held, &format!("d{:02}", i));
    }
    if q.len() != 32 || q.free() != 0 {
        return Err("ten pushes did not give 32 entries and no free slot");
    }
    // What the reclaim pass does with a dentry that stays: the oldest
    // entry comes off and goes to the end. That pop frees no slot (its
    // chunk still holds entries), so the push needs a chunk of its own.
    // The first version of the storage pushed without looking.
    let stays = match chunked_pop(&mut q) {
        Some(name) if name == "c08" => name,
        _ => return Err("the oldest entry is not the first one put back"),
    };
    if q.free() != 0 {
        return Err("a pop from a chunk that still holds entries freed a slot");
    }
    chunked_push(&mut q, &mut held, &stays);
    if q.len() != 32 || q.free() != 7 {
        return Err("putting one entry back did not leave 32 entries and 7 free slots");
    }
    // A push on a queue with no spare chunk left.
    chunked_push(&mut q, &mut held, "e");
    if q.len() != 33 || q.free() != 6 {
        return Err("the push after a full queue did not get a new chunk");
    }
    let mut want: Vec<String> = first[9..].to_vec();
    want.extend((0..10).map(|i| format!("d{:02}", i)));
    want.push(first[8].clone());
    want.push(String::from("e"));
    for name in &want {
        match chunked_pop(&mut q) {
            Some(got) if got == *name => {}
            Some(_) => return Err("the entries did not leave in the order they came"),
            None => return Err("the queue ended early"),
        }
    }
    // Chunks the pops emptied: the first became the spare, the others
    // were freed. The last chunk keeps its six free slots.
    if q.len() != 0 || q.pop_front().is_some() || q.free() != 14 {
        return Err("the queue is not empty with a partly used last chunk and one spare");
    }
    Ok("33 entries through chunks of 8 left in order; chunks added only for a full queue")
}

pub fn test_dentry_reclaim() {
    test_group_start(NAME);

    match chunked_queue_check() {
        Ok(note) => test_pass(&format!("the reclaim list's chunked storage: {}", note)),
        Err(why) => test_fail("the reclaim list's chunked storage", why),
    }
    macro_rules! check {
        ($name:expr, $cond:expr, $($arg:tt)*) => {
            if $cond {
                test_pass($name);
            } else {
                test_fail($name, &format!($($arg)*));
            }
        };
    }

    match crate::fs::mount::do_mount("none", MP, "tmpfs", 0, None) {
        Ok(()) => test_pass("dentry reclaim: the tmpfs of the test is mounted"),
        Err(e) => {
            // Mounted already by an earlier run: the directory resolves.
            if vfs::path_lookup(MP, 0).is_err() {
                test_fail("dentry reclaim: the tmpfs of the test is mounted", &format!("errno {}", -e));
                return;
            }
            test_pass("dentry reclaim: the tmpfs of the test is mounted");
        }
    }

    if let Err(e) = make_tree() {
        test_fail("dentry reclaim: the tree is made", &format!("errno {}", -e));
        return;
    }
    test_pass("dentry reclaim: the tree is made");

    let live_before = dentry::dentry_live_count();
    // Holders of one file dentry right after its creation: the parent's
    // map and this lookup. The pass itself is not called here: with this
    // lookup's Arc held, the dentry has the two holders a pass's own Arc
    // gives it, and the pass would take it for unused.
    let holders = {
        let one = dentry_at(&format!("{}/d0", MP)).and_then(|d| d.lookup_child("f0"));
        one.as_ref().map(|d| Arc::strong_count(d)).unwrap_or(0)
    };

    // ---- nothing uses the tree: all of it goes --------------------------
    let removed = reclaim_all();
    let live_after = dentry::dentry_live_count();
    check!("dentry reclaim: the unused tree leaves the dentry tree",
        removed >= DIRS * FILES + DIRS,
        "{} removed, at least {} expected (park ready {}, list {}, reclaimed so far {}, \
         one file dentry is held by {})",
        removed, DIRS * FILES + DIRS, dentry::dentry_reclaim_ready(),
        dentry::dentry_reclaim_list_len(), dentry::dentry_reclaimed_count(), holders);
    check!("dentry reclaim: the dentry objects are freed",
        live_after + DIRS * FILES + DIRS <= live_before,
        "{} before, {} after, {} dentries of the tree", live_before, live_after,
        DIRS * FILES + DIRS);

    // ---- the files are still there, with their inode numbers ------------
    let mut inos = Vec::new();
    let mut missing = 0;
    for d in 0..DIRS {
        if ino_at(&format!("{}/d{}", MP, d)) == 0 {
            missing += 1;
        }
        for f in 0..FILES {
            let ino = ino_at(&format!("{}/d{}/f{}", MP, d, f));
            if ino == 0 {
                missing += 1;
            }
            inos.push(ino);
        }
    }
    check!("dentry reclaim: every path resolves again after the reclaim",
        missing == 0, "{} paths do not resolve", missing);
    let distinct = {
        let mut v = inos.clone();
        v.sort_unstable();
        v.dedup();
        v.len()
    };
    check!("dentry reclaim: the inode numbers are one per file",
        distinct == DIRS * FILES, "{} distinct for {} files", distinct, DIRS * FILES);

    // ---- the lookups brought the dentries back; they go again -----------
    let live_back = dentry::dentry_live_count();
    check!("dentry reclaim: a lookup brings the dentries back",
        live_back > live_after, "{} after the reclaim, {} after the lookups",
        live_after, live_back);
    let again = reclaim_all();
    let live_again = dentry::dentry_live_count();
    check!("dentry reclaim: the second pass removes them again",
        again >= DIRS * FILES + DIRS && live_again <= live_after + 1,
        "{} removed; {} after the first pass, {} now", again, live_after, live_again);

    // ---- an open file keeps its dentry and the path to it ---------------
    let open_path = format!("{}/d{}/f{}", MP, DIRS - 1, FILES - 1);
    let fd = match vfs::file_open(&open_path, FileFlags::O_RDONLY, 0) {
        Ok(fd) => fd,
        Err(e) => {
            test_fail("dentry reclaim: a file is open", &format!("errno {}", -e));
            return;
        }
    };
    let open_ino = ino_at(&open_path);
    reclaim_all();
    let live_pinned = dentry::dentry_live_count();
    // (in a block: the Arcs of this check must not keep the dentries
    // alive past the close below)
    let (dir_found, file_found, same_inode) = {
        let mp = dentry_at(MP);
        let dir = mp.as_ref().and_then(|m| m.lookup_child(&format!("d{}", DIRS - 1)));
        let file_d = dir.as_ref().and_then(|d| d.lookup_child(&format!("f{}", FILES - 1)));
        (dir.is_some(), file_d.is_some(), ino_at(&open_path) == open_ino)
    };
    check!("dentry reclaim: the dentry of an open file and its parent stay",
        file_found && dir_found && same_inode,
        "parent found {}, file dentry found {}", dir_found, file_found);
    check!("dentry reclaim: the pass removes nothing else meanwhile",
        live_pinned >= live_after + 2 && live_pinned <= live_after + 8,
        "{} after the first pass, {} with one file open", live_after, live_pinned);
    // SAFETY: the descriptor was installed for this task above.
    unsafe {
        close_file_fd(fd);
    }
    let after_close = reclaim_all();
    check!("dentry reclaim: the closed file's dentries go too",
        after_close >= 2 && dentry::dentry_live_count() <= live_after + 1,
        "{} removed, {} live", after_close, dentry::dentry_live_count());

    // ---- a tmpfs file keeps its content, mode and number across it ----
    // The inode object went with the dentry (nothing held it); the path
    // resolves to an inode built again from the filesystem's own node.
    let keep = format!("{}/keep", MP);
    let kept: &[u8] = b"kept across the reclaim\n";
    let kfd = match vfs::file_open(
        &keep,
        FileFlags::O_WRONLY | FileFlags::O_CREAT | FileFlags::O_TRUNC,
        0o600,
    ) {
        Ok(fd) => fd,
        Err(e) => {
            test_fail(
                "dentry reclaim: a file with content is made",
                &format!("errno {}", -e),
            );
            return;
        }
    };
    let wrote = vfs::file_write(kfd, kept, kept.len());
    // SAFETY: the descriptor was installed for this task above.
    unsafe {
        close_file_fd(kfd);
    }
    let chmod = vfs::vfs_chmod(&keep, 0o640);
    let keep_ino = ino_at(&keep);
    reclaim_all();
    let keep_gone = dentry_at(MP).is_some_and(|m| m.lookup_child("keep").is_none());
    let mut buf = [0u8; 64];
    let buf_len = buf.len();
    let read = match vfs::file_open(&keep, FileFlags::O_RDONLY, 0) {
        Ok(fd) => {
            let r = vfs::file_read(fd, &mut buf, buf_len);
            // SAFETY: the descriptor was installed for this task above.
            unsafe {
                close_file_fd(fd);
            }
            r
        }
        Err(e) => Err(e),
    };
    let keep_now = dentry_at(&keep).and_then(|d| d.get_inode());
    check!(
        "dentry reclaim: a tmpfs file keeps its content, mode and inode number",
        wrote == Ok(kept.len())
            && chmod.is_ok()
            && keep_gone
            && read == Ok(kept.len())
            && buf[..kept.len()] == *kept
            && keep_now.as_ref().is_some_and(|i| i.ino == keep_ino)
            && keep_now
                .as_ref()
                .is_some_and(|i| i.mode.bits() & 0o7777 == 0o640),
        "written {:?}, chmod {:?}, the dentry left {}, read {:?}, inode {} then {}, mode {:o}",
        wrote,
        chmod,
        keep_gone,
        read,
        keep_ino,
        keep_now.as_ref().map(|i| i.ino).unwrap_or(0),
        keep_now
            .as_ref()
            .map(|i| i.mode.bits() & 0o7777)
            .unwrap_or(0)
    );

    // ---- a socket bound to a path stays reachable across it -------------
    // The socket pins the node's inode and nothing else: its dentry is
    // the parent's alone, so the pass takes it. A connect by path then
    // finds the node again and, through its identity, this socket.
    let sock_path = format!("{}/sock", MP);
    let (bound, sock_left, connected, queued, said) = socket_across_reclaim(&sock_path);
    check!(
        "dentry reclaim: a socket bound to a path is reached again after its dentry's reclaim",
        bound && sock_left && connected && queued == Ok(1),
        "bound {}, its dentry left {}, connect by path {}, one byte queued on the accepted side {:?}; {}",
        bound,
        sock_left,
        connected,
        queued,
        said
    );
    let _ = vfs::vfs_unlink(&sock_path);

    // ---- a mount point keeps its dentry ----------------------------------
    let mnt_path = format!("{}/mnt", MP);
    if let Err(e) = vfs::vfs_mkdir(&mnt_path, 0o755) {
        test_fail("dentry reclaim: the mount point is made", &format!("errno {}", -e));
        return;
    }
    if let Err(e) = crate::fs::mount::do_mount("none", &mnt_path, "tmpfs", 0, None) {
        test_fail("dentry reclaim: a tmpfs is mounted on it", &format!("errno {}", -e));
        return;
    }
    let inner = format!("{}/inner", mnt_path);
    if let Err(e) = vfs::vfs_mkdir(&inner, 0o755) {
        test_fail("dentry reclaim: a directory is made inside the mount", &format!("errno {}", -e));
        return;
    }
    reclaim_all();
    let mount_kept = dentry_at(MP).is_some_and(|m| m.lookup_child("mnt").is_some_and(|m| m.has_mount()));
    check!("dentry reclaim: the mount point survives the reclaim",
        ino_at(&inner) != 0 && mount_kept,
        "the directory inside the mount resolves: {}; the mount is still on its dentry: {}",
        ino_at(&inner) != 0, mount_kept);
    let _ = vfs::vfs_umount(&mnt_path, false, false);
}
