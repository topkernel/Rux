//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! Simplified framebuffer driver (for QEMU RISC-V virt platform)
//!
//! Directly uses QEMU's framebuffer MMIO region
//!
//! QEMU RISC-V virt platform default framebuffer configuration:
//! - Address: 0x10000000 (but usually configured via device tree)
//! - Size: 1024x768 (default)
//! - Format: xRGB 32bpp

use crate::println;
use super::{FrameBuffer, FrameBufferInfo};

/// QEMU RISC-V virt platform default framebuffer address
const FB_DEFAULT_ADDR: u64 = crate::arch::mm::memory_layout::mmio_alias(0x10000000);

/// Default framebuffer dimensions - from config
const FB_DEFAULT_WIDTH: u32 = crate::config::FB_DEFAULT_WIDTH as u32;
const FB_DEFAULT_HEIGHT: u32 = crate::config::FB_DEFAULT_HEIGHT as u32;

/// Simplified Framebuffer information
pub struct SimpleFrameBufferInfo {
    /// Framebuffer physical address
    pub addr: u64,
    /// Framebuffer size (bytes)
    pub size: u32,
    /// Width (pixels)
    pub width: u32,
    /// Height (pixels)
    pub height: u32,
    /// Bytes per row
    pub stride: u32,
}

/// Probe and initialize simplified framebuffer
pub fn probe_simple_framebuffer() -> Option<SimpleFrameBufferInfo> {
    // Use default configuration for now
    // TODO: Read actual configuration from device tree
    let fb_addr = FB_DEFAULT_ADDR;
    let fb_width = FB_DEFAULT_WIDTH;
    let fb_height = FB_DEFAULT_HEIGHT;
    let fb_stride = fb_width * 4; // 32bpp
    let fb_size = fb_stride * fb_height;

    Some(SimpleFrameBufferInfo {
        addr: fb_addr,
        size: fb_size,
        width: fb_width,
        height: fb_height,
        stride: fb_stride,
    })
}

/// Create a simplified framebuffer
pub fn create_framebuffer(info: &SimpleFrameBufferInfo) -> Option<FrameBuffer> {
    {
        // FrameBuffer::new routes through MmioRegion (INV-MMIO-1) — the
        // device-window construction owns its own audit.
        let fb = FrameBuffer::new(info.addr, FrameBufferInfo {
            addr: info.addr,
            size: info.size,
            width: info.width,
            height: info.height,
            stride: info.stride,
            format: 1, // xRGB
        });
        Some(fb)
    }
}


// ==== moved from core/src/drivers/hotpath.rs (p23 shrink, drivers lane) ====
// (imports for the moved items are resolved by the crate-root re-exports
//  and the use statements already present; add per-item imports below if the
//  compiler asks)
/// Color constants (xRGB format)
pub mod color {
    pub const BLACK: u32 = 0xFF000000;
    pub const WHITE: u32 = 0xFFFFFFFF;
    pub const RED: u32 = 0xFFFF0000;
    pub const GREEN: u32 = 0xFF00FF00;
    pub const BLUE: u32 = 0xFF0000FF;
    pub const YELLOW: u32 = 0xFFFFFF00;
    pub const CYAN: u32 = 0xFF00FFFF;
    pub const MAGENTA: u32 = 0xFFFF00FF;
    pub const GRAY: u32 = 0xFF808080;
    pub const DARK_GRAY: u32 = 0xFF404040;
    pub const LIGHT_BLUE: u32 = 0xFF0000FF;
}
