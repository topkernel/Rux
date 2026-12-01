//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! /proc/kallsyms — the kernel symbol table (Linux's
//! fs/proc/kallsyms.c).
//!
//! Linux's format is one symbol per line:
//!
//! ```text
//! ffffffff81000000 T _text
//! ffffffff810001a0 T startup_64
//! ```
//!
//! The address, the ELF symbol type letter and the symbol name. Rux
//! prints the DEMANGLED name: the kernel is built with Rust's v0
//! mangling, so the raw ELF names ("_RNvMs3_NtNtCslPv9FFGBN4x_3rux...")
//! would be unreadable in a file whose whole purpose is to be read.
//!
//! Linux masks the addresses with `kptr_restrict` (all zeros for
//! unprivileged readers); Rux implements the same knob
//! (`debug::ksyms::kptr_restrict`, /proc/sys/kernel/kptr_restrict):
//! level 0 renders real addresses, level 1 masks unless the reader
//! holds CAP_SYSLOG, level 2 masks for everyone.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Generate /proc/kallsyms content.
pub fn generate() -> Vec<u8> {
    let mut out = String::new();
    if crate::debug::ksyms::table_valid() {
        // kernel.kptr_restrict (the reference's kallsyms_show_value):
        // masked rows print all-zero addresses, the symbol name/type
        // stay visible.
        let show_addr = crate::debug::ksyms::addresses_visible();
        for (idx, (_off, addr, _size, typ)) in crate::debug::ksyms::INDEX.iter().enumerate() {
            let name = crate::debug::ksyms::symbol_name(idx);
            // Linux prints the symbol name verbatim (fs/proc/kallsyms.c)
            // — the demangled Rust name IS the name; no prefix is added.
            if show_addr {
                out.push_str(&format!("{:016x} {} {}\n", addr, *typ as char, name));
            } else {
                out.push_str(&format!("{:016x} {} {}\n", 0u64, *typ as char, name));
            }
        }
    }
    out.into_bytes()
}
