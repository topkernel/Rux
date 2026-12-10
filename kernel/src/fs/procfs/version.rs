//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! /proc/version - Kernel version information

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use alloc::format;

/// Generate /proc/version content
///
/// `{KERNEL_NAME} version <release> (buildd@host) (compiler) #<build>` —
/// the exact prefix systemd/dpkg-style parsers tokenize on. The release
/// IS uname -r (both come from Kernel.toml [general].version) so the two
/// sources cannot disagree (they used to: uname hardcoded one string,
/// this file composed another).
///
/// The build identity (commit, profile, build time) is appended in the
/// Linux `#<build>` slot's spirit: a running kernel can always be matched
/// against a commit, which is what tells a fresh binary from a stale one
/// (ttydev lane, 2026-11-16).
pub fn generate() -> Vec<u8> {
    format!(
        "{} version {} (buildd@rux) (rustc {}) #{} {} {} SMP\n",
        crate::config::KERNEL_NAME,
        crate::config::KERNEL_VERSION,
        option_env!("RUSTC_VERSION").unwrap_or("unknown"),
        option_env!("RUX_GIT_COMMIT").unwrap_or("unknown"),
        option_env!("RUX_BUILD_PROFILE").unwrap_or("unknown"),
        option_env!("BUILD_TIME").unwrap_or("unknown"),
    )
    .into_bytes()
}

/// Get short version string (for uname)
pub fn get_version_string() -> &'static str {
    crate::config::KERNEL_VERSION
}
