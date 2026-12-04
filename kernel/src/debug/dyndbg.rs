//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Dynamic debug — the reference's kernel/debug/dynamic_debug.c.
//!
//! Every `pr_debug!` call site is a SITE: a (file, line, format) row
//! generated from the source tree by kernel/build.rs
//! (`emit_dyndbg_sites`, OUT_DIR/dyndbg_sites.rs) plus a run-time flags
//! word. Sites are DISABLED by default; the control file lists them and
//! arms them at run time with the reference's query language:
//!
//! ```text
//! /sys/kernel/debug/dynamic_debug/control
//! read:
//!   process/fork.rs:523 [rux]pr_debug -p "fork: parent={}, child={}..."
//! write (one query per write, selectors then a flags op):
//!   echo 'file process/fork.rs +p'   > control   # arm every site in the file
//!   echo 'file process/fork.rs line 1159 +p' > control
//!   echo 'format vfork: -p'          > control   # disarm by format substring
//!   echo 'file mm/brk.rs =p'         > control   # set flags exactly
//! ```
//!
//! flags: `p` = printk (the only flag; the reference's l/m/t flags have
//! no Rux counterpart yet).
//!
//! Fire path (`fire`, called from the `pr_debug!` macro): the call site
//! caches its row index in a per-site AtomicI32; resolved-and-armed-off
//! cost is two atomic loads and a branch. Unresolved sites resolve once
//! against the static table (no allocation, no lock). Release builds
//! compile the whole module out (the macro is a no-op there) — the
//! design's rule that debug features are debug-build only.
//!
//! Divergences from the reference, kept on purpose:
//! - sites carry no function name, so `func` queries are rejected with
//!   EINVAL (the file/line/format selectors cover the same ground);
//! - the reference's `l`/`m`/`t` flags do not exist here.

#![forbid(unsafe_code)]

use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicI32, AtomicU32, Ordering};

/// The one supported flag: print through the log buffer.
pub const FLAG_P: u32 = 1;

/// One debug print site. `flags` is the run-time state; everything
/// else is fixed at build time.
pub struct Site {
    /// Path relative to kernel/src (the fire path normalizes `file!()`
    /// to the same spelling).
    pub file: &'static str,
    /// 1-based line of the `pr_debug!` invocation.
    pub line: u32,
    /// Run-time flags (FLAG_P = print through the log).
    pub flags: AtomicU32,
    /// The call site's format string (the listing's quote).
    pub fmt: &'static str,
}

include!(concat!(env!("OUT_DIR"), "/dyndbg_sites.rs"));

/// Normalize a `file!()` value to the table's spelling: the path after
/// the crate's `kernel/src/` (cargo spells it relative to the workspace
/// root; absolute paths from other drivers normalize the same way).
fn normalize_file(file: &str) -> &str {
    if let Some(pos) = file.rfind("kernel/src/") {
        return &file[pos + "kernel/src/".len()..];
    }
    if let Some(pos) = file.rfind("src/") {
        return &file[pos + "src/".len()..];
    }
    file
}

/// The `pr_debug!` fire path. `idx_slot` is the call site's cached row
/// index (-1 = unresolved). On the first hit the site resolves against
/// the static table; after that the armed-off cost is the two loads
/// and the branch below.
pub fn fire(idx_slot: &AtomicI32, file: &'static str, line: u32, args: fmt::Arguments) {
    let mut idx = idx_slot.load(Ordering::Relaxed);
    if idx < 0 {
        idx = resolve(file, line);
        idx_slot.store(idx, Ordering::Relaxed);
    }
    if idx < 0 {
        return; // not a table row in this build (cfg'd out at the source)
    }
    let site = &SITES[idx as usize];
    if site.flags.load(Ordering::Relaxed) & FLAG_P == 0 {
        return;
    }
    crate::printk::printk_ln(crate::printk::loglevel::KERN_DEBUG, args);
}

/// Exact (file, line) lookup. Linear over a ~200-row static table once
/// per site per boot.
fn resolve(file: &str, line: u32) -> i32 {
    let file = normalize_file(file);
    for (i, site) in SITES.iter().enumerate() {
        if site.line == line && site.file == file {
            return i as i32;
        }
    }
    -1
}

/// Register the debugfs control surface:
/// /sys/kernel/debug/dynamic_debug/control — the reference's
/// dynamic_debug.c file (mode 0644). Read = the full site listing
/// (`render_control`); write = one query per line (`apply_query`),
/// selectors then the flags op, `func` queries rejected with EINVAL.
/// Debug builds only — the module compiles out of release.
pub fn register() {
    use crate::fs::debugfs;
    if !debugfs::create_dir("/dynamic_debug") {
        crate::pr_warn!("dyndbg: could not create the debugfs dir — control file absent");
        return;
    }
    debugfs::create_file(
        "/dynamic_debug/control",
        0o644,
        || render_control(),
        Some(|buf: &[u8]| {
            // One query per line; the first failure wins (the reference
            // applies each written query and reports the last error).
            let text = core::str::from_utf8(buf).unwrap_or("");
            let mut rc = 0;
            for line in text.split('\n') {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let r = apply_query(line);
                if r < 0 {
                    rc = r;
                }
            }
            rc
        }),
    );
}

/// Render the control file's listing, the reference's shape:
///
/// ```text
/// process/fork.rs:523 [rux]pr_debug -p "fork: parent={}, child={}..."
/// ```
pub fn render_control() -> Vec<u8> {
    let mut out = alloc::string::String::new();
    for site in SITES.iter() {
        let flags = if site.flags.load(Ordering::Relaxed) & FLAG_P != 0 {
            " +p"
        } else {
            " -p"
        };
        out.push_str(site.file);
        out.push(':');
        out.push_str(&itoa(site.line));
        out.push_str(" [rux]pr_debug");
        out.push_str(flags);
        out.push_str(" \"");
        out.push_str(site.fmt);
        out.push_str("\"\n");
    }
    out.into_bytes()
}

fn itoa(mut v: u32) -> alloc::string::String {
    if v == 0 {
        return alloc::string::String::from("0");
    }
    let mut buf = [0u8; 10];
    let mut i = buf.len();
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    alloc::string::String::from_utf8(buf[i..].to_vec()).unwrap()
}

/// Apply one control-file query. Selectors (`file`, `line`, `format`)
/// narrow the row set; the flags op (`+p`/`-p`/`=p`) applies to it.
/// Returns 0 or -EINVAL. A query with no selector applies to every
/// site (the reference requires one; noted in the module header).
pub fn apply_query(input: &str) -> i32 {
    let input = input.trim();
    if input.is_empty() {
        return crate::errno::Errno::InvalidArgument.as_neg_i32();
    }
    let tokens: alloc::vec::Vec<&str> = input.split_whitespace().collect();

    // Selectors. `func` is rejected: Rux sites carry no fn name.
    let mut file_sel: Option<&str> = None;
    let mut line_sel: Option<u32> = None;
    let mut fmt_sel: Option<&str> = None;
    let mut flags_op: Option<(u8, u32)> = None; // ('+'|'-'|'=', mask)
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i] {
            "file" if i + 1 < tokens.len() => {
                file_sel = Some(tokens[i + 1]);
                i += 2;
            }
            "line" if i + 1 < tokens.len() => {
                match tokens[i + 1].parse::<u32>() {
                    Ok(v) => line_sel = Some(v),
                    Err(_) => return crate::errno::Errno::InvalidArgument.as_neg_i32(),
                }
                i += 2;
            }
            "format" if i + 1 < tokens.len() => {
                fmt_sel = Some(tokens[i + 1]);
                i += 2;
            }
            "func" => {
                crate::pr_warn!(
                    "dyndbg: func queries unsupported (sites carry file/line/format)"
                );
                return crate::errno::Errno::InvalidArgument.as_neg_i32();
            }
            t if t.len() >= 2 => {
                let (op, rest) = (t.as_bytes()[0], &t[1..]);
                if !matches!(op, b'+' | b'-' | b'=') {
                    return crate::errno::Errno::InvalidArgument.as_neg_i32();
                }
                let mut mask = 0u32;
                for f in rest.bytes() {
                    if f == b'p' {
                        mask |= FLAG_P;
                    } else {
                        return crate::errno::Errno::InvalidArgument.as_neg_i32();
                    }
                }
                flags_op = Some((op, mask));
                i += 1;
            }
            _ => return crate::errno::Errno::InvalidArgument.as_neg_i32(),
        }
    }
    let (op, mask) = match flags_op {
        Some(x) => x,
        None => return crate::errno::Errno::InvalidArgument.as_neg_i32(),
    };

    let mut changed = 0usize;
    for site in SITES.iter() {
        if let Some(f) = file_sel {
            if !site.file.ends_with(f) && !f.ends_with(site.file) {
                continue;
            }
        }
        if let Some(l) = line_sel {
            if site.line != l {
                continue;
            }
        }
        if let Some(needle) = fmt_sel {
            if !site.fmt.contains(needle) {
                continue;
            }
        }
        let old = site.flags.load(Ordering::Relaxed);
        let new = match op {
            b'+' => old | mask,
            b'-' => old & !mask,
            _ => mask,
        };
        site.flags.store(new, Ordering::Relaxed);
        changed += 1;
    }
    let _ = changed;
    0
}
