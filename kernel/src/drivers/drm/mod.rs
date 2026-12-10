//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Minimal DRM/KMS character devices (/dev/dri/card0 + /dev/dri/renderD128)
//!
//! Implements just enough of the Linux DRM ioctl surface for the
//! OpenHarmony display HDI stack:
//!
//! - composer (drivers/peripheral/display/composer): drmSetClientCap
//!   (UNIVERSAL_PLANES + ATOMIC), drmSetMaster/drmIsMaster,
//!   drmModeGetResources/Crtc/Encoder/Connector/Plane(+Properties),
//!   drmModeCreatePropertyBlob, drmModeAddFB2/RmFB, drmPrimeFDToHandle,
//!   GEM_CLOSE, drmModeAtomicCommit and drmWaitVBlank.
//! - buffer allocator (drivers/peripheral/display/buffer on renderD128):
//!   drmDropMaster, DRM_IOCTL_MODE_CREATE_DUMB / DESTROY_DUMB,
//!   drmPrimeHandleToFD, plus mmap() and DMA_BUF_IOCTL_SYNC on the
//!   exported prime fd.
//! - an X server on the modesetting driver: drmModeSetCrtc,
//!   drmModeAddFB2 on a mapped dumb buffer, drmModeDirtyFB for its
//!   ShadowFB updates, and the pointer through drmModeSetCursor2 and
//!   drmModeMoveCursor.
//!
//! Scanout is backed by the virtio-gpu 2D device: every GEM object that
//! an atomic commit puts on the primary plane gets its own virtio
//! RESOURCE_CREATE_2D + ATTACH_BACKING; a flip is TRANSFER_TO_HOST_2D +
//! (SET_SCANOUT when the resource changes) + RESOURCE_FLUSH, and a
//! DIRTYFB call is the same for the rectangles it names. The pointer is
//! the CRTC's cursor plane behind the legacy calls, as in the reference:
//! the buffer handle becomes a 64x64 ARGB framebuffer, a new image is
//! TRANSFER_TO_HOST_2D followed by UPDATE_CURSOR on the cursor queue,
//! and a move is MOVE_CURSOR.
//!
//! The DRM object model is fixed and tiny (one CRTC/encoder/connector/
//! primary plane), mirroring how QEMU virtio-gpu presents itself. The
//! plane exposes the rockchip-style "NAME"/"PLANE_MASK" enum/bitmask
//! properties the OH composer matches planes with. The cursor plane is
//! not in the plane list: a client that asks for universal planes gets
//! the primary plane.
#![forbid(unsafe_code)]

use alloc::alloc::{alloc_zeroed, dealloc, Layout};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::mm::vma::{Vma, VmaOps};
use crate::sync::spinlock::Spinlock;

// ============================================================================
// Device numbers / nodes
// ============================================================================

/// Linux DRM primary-node major.
const DRM_MAJOR: u32 = 226;
/// Same, exposed for the sysfs class registration (dev/char link names).
pub const DRM_MAJOR_NUM: u32 = DRM_MAJOR;
/// /dev/dri/card0 (primary node, opened by the composer).
pub const DEV_DRM_CARD0: crate::fs::dev_t::DevNo = crate::fs::dev_t::DevNo::new(DRM_MAJOR, 0);
/// /dev/dri/renderD128 (render node, opened by the gbm gralloc).
pub const DEV_DRM_RENDER: crate::fs::dev_t::DevNo = crate::fs::dev_t::DevNo::new(DRM_MAJOR, 128);

// ============================================================================
// KMS object IDs (single fixed pipeline)
// ============================================================================

const OBJ_CRTC: u32 = 40;
const OBJ_ENCODER: u32 = 41;
const OBJ_CONNECTOR: u32 = 42;
const OBJ_PLANE: u32 = 43;

/// Property IDs (the composer looks properties up by NAME through
/// OBJ_GETPROPERTIES + GETPROPERTY; the ids themselves are arbitrary).
const PROP_CRTC_ACTIVE: u32 = 1;
const PROP_CRTC_MODE_ID: u32 = 2;
const PROP_CRTC_OUTFENCE: u32 = 3;
const PROP_CRTC_PLANE_MASK: u32 = 4;
const PROP_CONN_DPMS: u32 = 5;
const PROP_CONN_CRTC_ID: u32 = 6;
const PROP_CONN_BRIGHTNESS: u32 = 7;
const PROP_PLANE_TYPE: u32 = 8;
const PROP_PLANE_FB_ID: u32 = 9;
const PROP_PLANE_CRTC_ID: u32 = 10;
const PROP_PLANE_CRTC_X: u32 = 11;
const PROP_PLANE_CRTC_Y: u32 = 12;
const PROP_PLANE_CRTC_W: u32 = 13;
const PROP_PLANE_CRTC_H: u32 = 14;
const PROP_PLANE_SRC_X: u32 = 15;
const PROP_PLANE_SRC_Y: u32 = 16;
const PROP_PLANE_SRC_W: u32 = 17;
const PROP_PLANE_SRC_H: u32 = 18;
const PROP_PLANE_ZPOS: u32 = 19;
const PROP_PLANE_IN_FENCE_FD: u32 = 20;
const PROP_PLANE_NAME: u32 = 21;

/// DRM_MODE_PROP_* flag bits (uapi).
const DRM_MODE_PROP_RANGE: u32 = 1 << 1;
const DRM_MODE_PROP_ENUM: u32 = 1 << 3;
const DRM_MODE_PROP_BLOB: u32 = 1 << 4;
const DRM_MODE_PROP_BITMASK: u32 = 1 << 5;
const DRM_MODE_PROP_SIGNED_RANGE: u32 = 2 << 6;
const DRM_MODE_PROP_ATOMIC: u32 = 0x8000_0000;
const DRM_MODE_PROP_IMMUTABLE: u32 = 1 << 2;

/// One (name, flags, enums, value, values[]) description of a property.
#[derive(Clone, Copy)]
struct PropDesc {
    prop_id: u32,
    name: &'static str,
    flags: u32,
    /// (enum-name, enum-value) pairs for ENUM/BITMASK props.
    enums: &'static [(&'static str, u64)],
    /// Current value of the property on its owning object.
    value: u64,
    /// For RANGE props: [min, max]; for ENUM props: the enum values
    /// (count == enums.len()).
    values: &'static [u64],
}

const U64_MAX: u64 = u64::MAX;
const I64_MIN: u64 = i64::MIN as u64;

/// Property set for one object: (prop, type-tag) is implicit per list.
fn crtc_props() -> [PropDesc; 4] {
    [
        PropDesc {
            prop_id: PROP_CRTC_ACTIVE,
            name: "ACTIVE",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 1,
            values: &[0, 1],
        },
        PropDesc {
            prop_id: PROP_CRTC_MODE_ID,
            name: "MODE_ID",
            flags: DRM_MODE_PROP_BLOB | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[],
        },
        PropDesc {
            prop_id: PROP_CRTC_OUTFENCE,
            name: "OUT_FENCE_PTR",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[0, U64_MAX],
        },
        PropDesc {
            prop_id: PROP_CRTC_PLANE_MASK,
            name: "PLANE_MASK",
            flags: DRM_MODE_PROP_BITMASK | DRM_MODE_PROP_ATOMIC,
            // Bit positions mirror the rockchip plane-mask the composer
            // parses (DrmCrtc::Init): enum "Smart0" at bit 12 sets
            // mPlaneMask |= SMART0_MASK, which then matches a plane
            // whose NAME enum is "Smart0-win0".
            enums: &[
                ("Cluster0", 0),
                ("Cluster1", 2),
                ("Esmart0", 4),
                ("Esmart1", 8),
                ("Smart0", 12),
                ("Smart1", 16),
            ],
            value: (1 << 0) | (1 << 2) | (1 << 4) | (1 << 8) | (1 << 12) | (1 << 16),
            values: &[],
        },
    ]
}

fn connector_props() -> [PropDesc; 3] {
    [
        PropDesc {
            prop_id: PROP_CONN_DPMS,
            name: "DPMS",
            flags: DRM_MODE_PROP_ENUM | DRM_MODE_PROP_ATOMIC,
            enums: &[("On", 0), ("Standby", 1), ("Suspend", 2), ("Off", 3)],
            value: 0,
            values: &[0, 1, 2, 3],
        },
        PropDesc {
            prop_id: PROP_CONN_CRTC_ID,
            name: "CRTC_ID",
            flags: DRM_MODE_PROP_ATOMIC, // OBJECT type carries no flag bits
            enums: &[],
            value: OBJ_CRTC as u64,
            values: &[],
        },
        PropDesc {
            prop_id: PROP_CONN_BRIGHTNESS,
            name: "brightness",
            flags: DRM_MODE_PROP_RANGE,
            enums: &[],
            value: 255,
            values: &[0, 255],
        },
    ]
}

fn plane_props() -> [PropDesc; 13] {
    [
        PropDesc {
            prop_id: PROP_PLANE_TYPE,
            name: "type",
            flags: DRM_MODE_PROP_ENUM | DRM_MODE_PROP_IMMUTABLE,
            enums: &[("Overlay", 0), ("Primary", 1), ("Cursor", 2)],
            value: 1, // DRM_PLANE_TYPE_PRIMARY
            values: &[0, 1, 2],
        },
        PropDesc {
            prop_id: PROP_PLANE_FB_ID,
            name: "FB_ID",
            flags: DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[],
        },
        PropDesc {
            prop_id: PROP_PLANE_CRTC_ID,
            name: "CRTC_ID",
            flags: DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[],
        },
        PropDesc {
            prop_id: PROP_PLANE_CRTC_X,
            name: "CRTC_X",
            flags: DRM_MODE_PROP_SIGNED_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[I64_MIN, U64_MAX],
        },
        PropDesc {
            prop_id: PROP_PLANE_CRTC_Y,
            name: "CRTC_Y",
            flags: DRM_MODE_PROP_SIGNED_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[I64_MIN, U64_MAX],
        },
        PropDesc {
            prop_id: PROP_PLANE_CRTC_W,
            name: "CRTC_W",
            flags: DRM_MODE_PROP_SIGNED_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[I64_MIN, U64_MAX],
        },
        PropDesc {
            prop_id: PROP_PLANE_CRTC_H,
            name: "CRTC_H",
            flags: DRM_MODE_PROP_SIGNED_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[I64_MIN, U64_MAX],
        },
        PropDesc {
            prop_id: PROP_PLANE_SRC_X,
            name: "SRC_X",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[0, U64_MAX],
        },
        PropDesc {
            prop_id: PROP_PLANE_SRC_Y,
            name: "SRC_Y",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[0, U64_MAX],
        },
        PropDesc {
            prop_id: PROP_PLANE_SRC_W,
            name: "SRC_W",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[0, U64_MAX],
        },
        PropDesc {
            prop_id: PROP_PLANE_SRC_H,
            name: "SRC_H",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[0, U64_MAX],
        },
        PropDesc {
            prop_id: PROP_PLANE_ZPOS,
            name: "zpos",
            flags: DRM_MODE_PROP_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: 0,
            values: &[0, 255],
        },
        PropDesc {
            prop_id: PROP_PLANE_IN_FENCE_FD,
            name: "IN_FENCE_FD",
            flags: DRM_MODE_PROP_SIGNED_RANGE | DRM_MODE_PROP_ATOMIC,
            enums: &[],
            value: u64::MAX, // -1
            values: &[I64_MIN, 0x7fff_ffff],
        },
    ]
}

/// The plane "NAME" enum property (rockchip plane-name style; queried
/// separately because it rides on plane_props' tail).
fn plane_name_prop() -> PropDesc {
    PropDesc {
        prop_id: PROP_PLANE_NAME,
        name: "NAME",
        flags: DRM_MODE_PROP_ENUM,
        // "Smart0-win0" (value 12) is the win-type the composer's
        // planeTypeNames table maps to DRM_PLANE_TYPE_SMART0_WIN0, which
        // intersects the CRTC PLANE_MASK (Smart0 -> 0xf000) nonzero.
        enums: &[
            ("Cluster0-win0", 0),
            ("Cluster0-win1", 1),
            ("Cluster1-win0", 2),
            ("Cluster1-win1", 3),
            ("Esmart0-win0", 4),
            ("Esmart0-win1", 5),
            ("Esmart0-win2", 6),
            ("Esmart0-win3", 7),
            ("Esmart1-win0", 8),
            ("Esmart1-win1", 9),
            ("Esmart1-win2", 10),
            ("Esmart1-win3", 11),
            ("Smart0-win0", 12),
            ("Smart0-win1", 13),
            ("Smart0-win2", 14),
            ("Smart0-win3", 15),
            ("Smart1-win0", 16),
            ("Smart1-win1", 17),
            ("Smart1-win2", 18),
            ("Smart1-win3", 19),
        ],
        value: 12, // Smart0-win0
        values: &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19],
    }
}

// ============================================================================
// Fixed mode (matches the virtio-gpu scanout QEMU was started with)
// ============================================================================

/// The single display mode exposed on the connector. Struct layout is
/// uapi struct drm_mode_modeinfo (68 bytes: the horizontal/vertical
/// fields are __u16 — the old "72" here overran libdrm's exactly-sized
/// modeinfo array by 4 bytes, corrupting the caller's heap: the OH
/// composer devhost took a user-mode #GP in ld.so right after its second
/// GETCONNECTOR and died (r9, "RegHotPlugCallback_ failed 29189" =
/// IPC ServiceDied — every later screen/hotplug registration lost its
/// service).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DrmModeInfo {
    pub clock: u32,
    pub hdisplay: u16,
    pub hsync_start: u16,
    pub hsync_end: u16,
    pub htotal: u16,
    pub hskew: u16,
    pub vdisplay: u16,
    pub vsync_start: u16,
    pub vsync_end: u16,
    pub vtotal: u16,
    pub vscan: u16,
    pub vrefresh: u32,
    pub flags: u32,
    pub type_: u32,
    pub name: [u8; 32],
}

const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
const DRM_MODE_TYPE_DRIVER: u32 = 1 << 6;
const DRM_MODE_FLAG_NHSYNC: u32 = 1 << 1;
const DRM_MODE_FLAG_NVSYNC: u32 = 1 << 2;
/// DRM_MODE_CONNECTOR_DSI.
const DRM_MODE_CONNECTOR_DSI: u32 = 16;
/// DRM_MODE_ENCODER_DSI.
const DRM_MODE_ENCODER_DSI: u32 = 6;
/// DRM_MODE_CONNECTED.
const DRM_MODE_CONNECTED: u32 = 1;

fn fixed_mode_name(w: u32, h: u32) -> [u8; 32] {
    let mut name = [0u8; 32];
    let label = alloc::format!("{}x{}", w, h);
    let n = label.len().min(31);
    name[..n].copy_from_slice(&label.as_bytes()[..n]);
    name
}

fn current_mode() -> DrmModeInfo {
    let (w, h) = match crate::drivers::gpu::get_framebuffer_info() {
        Some(i) => (i.width, i.height),
        None => (720, 1280),
    };
    // 60 Hz CVT-ish timing: htotal = w + 80, vtotal = h + 80.
    let htotal = w + 80;
    let vtotal = h + 80;
    let clock = (htotal as u64) * (vtotal as u64) * 60 / 1000;
    DrmModeInfo {
        name: fixed_mode_name(w, h),
        clock: clock as u32,
        hdisplay: w as u16,
        hsync_start: (w + 20) as u16,
        hsync_end: (w + 60) as u16,
        htotal: htotal as u16,
        hskew: 0,
        vdisplay: h as u16,
        vsync_start: (h + 20) as u16,
        vsync_end: (h + 50) as u16,
        vtotal: vtotal as u16,
        vscan: 0,
        vrefresh: 60,
        flags: DRM_MODE_FLAG_NHSYNC | DRM_MODE_FLAG_NVSYNC,
        type_: DRM_MODE_TYPE_PREFERRED | DRM_MODE_TYPE_DRIVER,
    }
}

// ============================================================================
// ioctl numbers (Linux uapi encodings, x86_64/riscv64 LP64 sizes)
// ============================================================================

const fn ioc(dir: u32, nr: u32, size: u32) -> u32 {
    (dir << 30) | (size << 16) | (0x64 << 8) | nr
}

const DRM_IOCTL_VERSION: u32 = ioc(3, 0x00, 64);
const DRM_IOCTL_SET_VERSION: u32 = ioc(3, 0x07, 16);
const DRM_IOCTL_GET_CAP: u32 = ioc(3, 0x0c, 16);
const DRM_IOCTL_SET_CLIENT_CAP: u32 = ioc(1, 0x0d, 16);
const DRM_IOCTL_SET_MASTER: u32 = ioc(0, 0x1e, 0);
const DRM_IOCTL_DROP_MASTER: u32 = ioc(0, 0x1f, 0);
const DRM_IOCTL_AUTH_MAGIC: u32 = ioc(1, 0x11, 4);
const DRM_IOCTL_GEM_CLOSE: u32 = ioc(1, 0x09, 4);
/// Upstream libdrm's drm_gem_close passes drm_gem_close (8 bytes:
/// handle + pad), not a bare u32 — accept both encodings (the
/// 4-byte one predates the ABI audit; real clients send 8).
const DRM_IOCTL_GEM_CLOSE_8B: u32 = ioc(1, 0x09, 8);
const DRM_IOCTL_PRIME_HANDLE_TO_FD: u32 = ioc(3, 0x2d, 16);
/// Same ioctl with the CORRECT upstream size: struct drm_prime_handle
/// is 12 bytes (handle, flags, fd — no pad). The 16-byte constant above
/// was baked from a wrong layout, so OH libdrm's real
/// DRM_IOWR(0x2d, sizeof 12) fell through to ENOTTY — the gralloc
/// DrmAllocator logged "can not get fd from prime handle errno: 25"
/// after a successful CREATE_DUMB and every AllocMem failed, killing
/// the first real frame (r12). Match BOTH encodings.
/// Same ioctl with the CORRECT upstream size: struct drm_prime_handle
/// is 12 bytes (handle, flags, fd — no pad). The 16-byte constant above
/// was baked from a wrong layout, so OH libdrm's real
/// DRM_IOWR(0x2d, sizeof 12) fell through to ENOTTY — the gralloc
/// DrmAllocator logged "can not get fd from prime handle errno: 25"
/// after a successful CREATE_DUMB and every AllocMem failed, killing
/// the first real frame (r12). Match BOTH encodings.
const DRM_IOCTL_PRIME_HANDLE_TO_FD_12: u32 = ioc(3, 0x2d, 12);
const DRM_IOCTL_PRIME_FD_TO_HANDLE: u32 = ioc(3, 0x2e, 16);
/// Correct-size alias (see DRM_IOCTL_PRIME_HANDLE_TO_FD_12).
const DRM_IOCTL_PRIME_FD_TO_HANDLE_12: u32 = ioc(3, 0x2e, 12);

/// True when `request` is a PRIME_FD_TO_HANDLE ioctl number (either
/// size encoding) — io.rs uses this to catch imports aimed at a fd that
/// is not a DRM node (cross-process fd-number leaks fail exactly there).
pub fn is_prime_import_request(request: u32) -> bool {
    request == DRM_IOCTL_PRIME_FD_TO_HANDLE || request == DRM_IOCTL_PRIME_FD_TO_HANDLE_12
}

/// Bring-up oracle (compose-content): a prime import attempt that never
/// reaches the DRM dispatch means the caller's fd is NOT a DRM file —
/// the classic cross-process fd-number leak (a BufferHandle parcelled
/// without binder FDA fixup carries the SENDER's fd number). The gallium
/// swrast import path fails silently then ("eglCreateImageKHR failed,
/// error EGL_SUCCESS", zero kernel ioctls). io.rs calls this when it
/// sees a prime-import request number on a non-DRM fd (or a dead fd).
pub fn trace_foreign_prime_ioctl(request: u32, fd: i32, err: i32) {
    // Hunt tap (known-gap 4): rux:ohhunt (retired dfx=ohhunt) gates it off the default path.
    if !crate::trace::EVENT_OHHUNT.armed() {
        return;
    }
    if !is_prime_import_request(request) {
        return;
    }
    static FOREIGN_N: AtomicU32 = AtomicU32::new(0);
    let n = FOREIGN_N.fetch_add(1, Ordering::Relaxed);
    if n < 40 {
        crate::pr_warn!(
            "drm: prime-import on non-drm fd={} (err {}) pid={} #{}",
            fd,
            err,
            crate::process::current_pid(),
            n
        );
    }
}
const DRM_IOCTL_WAIT_VBLANK: u32 = ioc(3, 0x3a, 24);
const DRM_IOCTL_MODE_GETRESOURCES: u32 = ioc(3, 0xa0, 64);
// Sizes verified against the IMAGE's libdrm.so (constants embedded in
// drmModeGetCrtc/Encoder: 0xc06864a1 = 104, 0xc01464a6 = 20) and the
// host kernel uapi headers: struct drm_mode_crtc is 104 bytes
// (modeinfo is 68), drm_mode_get_encoder is 20, GEM_CLOSE carries a
// single u32. The wrong sizes (112/24/8) changed the encoded request
// number, so every real-libdrm call landed in the ENOTTY arm and the
// composer saw "can not get crtc/encoder".
const DRM_IOCTL_MODE_GETCRTC: u32 = ioc(3, 0xa1, 104);
const DRM_IOCTL_MODE_SETCRTC: u32 = ioc(3, 0xa2, 104);
const DRM_IOCTL_MODE_GETENCODER: u32 = ioc(3, 0xa6, 20);
const DRM_IOCTL_MODE_GETCONNECTOR: u32 = ioc(3, 0xa7, 80);
const DRM_IOCTL_MODE_GETPROPERTY: u32 = ioc(3, 0xaa, 64);
const DRM_IOCTL_MODE_SETPROPERTY: u32 = ioc(3, 0xab, 16);
const DRM_IOCTL_MODE_GETPROPBLOB: u32 = ioc(3, 0xac, 16);
const DRM_IOCTL_MODE_ADDFB: u32 = ioc(3, 0xae, 28);
const DRM_IOCTL_MODE_RMFB: u32 = ioc(3, 0xaf, 4);
const DRM_IOCTL_MODE_PAGE_FLIP: u32 = ioc(3, 0xb0, 24);
/// struct drm_mode_fb_dirty_cmd: fb_id, flags, color, num_clips (u32
/// each), clips_ptr (u64).
const DRM_IOCTL_MODE_DIRTYFB: u32 = ioc(3, 0xb1, 24);
// Upstream-libdrm encodings of the same two ioctls: libdrm builds
// MODE_RMFB with _IOR (dir=2) and MODE_PAGE_FLIP with _IOW (dir=1),
// while the table above used IOWR (dir=3) for both — a real libdrm
// client (drmModeRmFB / drmModePageFlip) would take ENOTTY (proven by
// the scanpaint painter: _IOW-encoded PAGE_FLIP returned ENOTTY until
// the painter switched to the dir-3 form). Accept both encodings; the
// dir-3 forms stay for whatever the baked-in image still sends.
const DRM_IOCTL_MODE_RMFB_LIBDRM: u32 = ioc(2, 0xaf, 4);
const DRM_IOCTL_MODE_PAGE_FLIP_LIBDRM: u32 = ioc(1, 0xb0, 24);
const DRM_IOCTL_MODE_CREATE_DUMB: u32 = ioc(3, 0xb2, 32);
const DRM_IOCTL_MODE_MAP_DUMB: u32 = ioc(3, 0xb3, 16);
const DRM_IOCTL_MODE_DESTROY_DUMB: u32 = ioc(3, 0xb4, 4);
const DRM_IOCTL_MODE_GETPLANERESOURCES: u32 = ioc(3, 0xb5, 16);
/// struct drm_mode_cursor: flags, crtc_id, x, y, width, height, handle.
const DRM_IOCTL_MODE_CURSOR: u32 = ioc(3, 0xa3, 28);
/// struct drm_mode_cursor2 adds the hotspot (hot_x, hot_y) after the handle.
const DRM_IOCTL_MODE_CURSOR2: u32 = ioc(3, 0xbb, 36);
/// DRM_MODE_CURSOR_BO: the call names the buffer (handle 0 hides the pointer).
const DRM_MODE_CURSOR_BO: u32 = 0x01;
/// DRM_MODE_CURSOR_MOVE: the call names the position.
const DRM_MODE_CURSOR_MOVE: u32 = 0x02;
const DRM_MODE_CURSOR_FLAGS: u32 = DRM_MODE_CURSOR_BO | DRM_MODE_CURSOR_MOVE;
const DRM_IOCTL_MODE_GETPLANE: u32 = ioc(3, 0xb6, 32);
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: u32 = ioc(3, 0xb9, 32);
const DRM_IOCTL_MODE_ADDFB2: u32 = ioc(3, 0xb8, 104);
/// NOTE: the OH image ships a libdrm that still uses the PRE-4.0
/// drm_mode_atomic layout (objs_ptr/count_props_ptr/props_ptr/
/// prop_values_ptr/user_data, 56 bytes) — not the mainline count_props
/// layout. Both /dev nodes and this driver must speak that layout.
const DRM_IOCTL_MODE_ATOMIC: u32 = ioc(3, 0xbc, 56);
const DRM_IOCTL_MODE_CREATEPROPBLOB: u32 = ioc(3, 0xbd, 16);
const DRM_IOCTL_MODE_DESTROYPROPBLOB: u32 = ioc(3, 0xbe, 4);
/// DRM_IOCTL_VIRTGPU_GETPARAM (virtio-gpu driver-private, nr 0x43).
const DRM_IOCTL_VIRTGPU_GETPARAM: u32 = ioc(3, 0x43, 16);

/// DRM_CAP_* ids queried through DRM_IOCTL_GET_CAP.
const DRM_CAP_DUMB_BUFFER: u64 = 0x1;
const DRM_CAP_VBLANK_HIGH_CRTC: u64 = 0x2;
const DRM_CAP_PRIME: u64 = 0x5;
const DRM_CAP_CURSOR_WIDTH: u64 = 0x8;
const DRM_CAP_CURSOR_HEIGHT: u64 = 0x9;
/// DRM_PRIME_CAP_IMPORT | DRM_PRIME_CAP_EXPORT.
const DRM_PRIME_CAPS: u64 = 0x3;

/// DRM_CLIENT_CAP_UNIVERSAL_PLANES / _ATOMIC.
const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;

/// DMA_BUF_IOCTL_SYNC (_IOW('b', 0, u64), issued on prime fds).
const DMA_BUF_IOCTL_SYNC: u32 = 0x4008_6200;

// ============================================================================
// GEM objects, framebuffers, blobs
// ============================================================================

/// A dumb-buffer backing store. Kernel-heap allocated (physically
/// contiguous — same discipline as the virtio-gpu framebuffer), mapped
/// to userspace by the mmap path and scanned out through its own virtio
/// 2D resource once flipped.
pub struct GemObject {
    pub id: u32,
    /// Kernel virtual address of the backing (linear map).
    pub kva: *mut u8,
    /// Physical address (what virtio ATTACH_BACKING wants).
    pub phys: u64,
    pub size: usize,
    layout: Layout,
    /// virtio-gpu 2D resource bound to this object (0 = none). Set on
    /// first scanout.
    virtio_res: AtomicU32,

    /// Mapping references (INV-VMA-5): one per VMA record whose pages
    /// are this object's (drm_gem_vm_open/close). The backing is
    /// kernel-heap memory shown to user space by physical address, so it
    /// may be released only at zero.
    vma_refs: AtomicU32,
    /// A GEM_CLOSE was issued on the handle while mappings or prime fds
    /// still referenced the object: the entry is kept for them alone
    /// and retires (vma_refs == 0, table the only Arc holder).
    handle_closed: AtomicBool,
    /// Jiffies at which the mapping count last fell to zero while
    /// `handle_closed` was set (0 = not idle). Retirement waits a grace
    /// interval from here: VMA surgery (mprotect split, mremap, a
    /// MAP_FIXED re-map) takes a record out of the tree and re-adds its
    /// pieces, and a surgeon preempted between the two must not find its
    /// object released.
    idle_since: AtomicU64,
}


impl Drop for GemObject {
    fn drop(&mut self) {
        let res = self.virtio_res.load(Ordering::Acquire);
        if res != 0 {
            // Best effort: release the host-side resource. Never runs
            // under the DRM state lock (see drm_state discipline).
            let _ = crate::drivers::gpu::with_gpu_device(|gpu| gpu.unref_resource(res));
        }
        // SAFETY: kva was allocated with exactly this layout in
        // create_dumb and never reallocated.
        crate::drivers::edges::raw_dealloc(self.kva, self.layout);
    }
}

struct FbObject {
    _gem: Arc<GemObject>,
    width: u32,
    height: u32,
    /// Row pitch in bytes (composer GEMs carry gralloc's 64-pixel
    /// alignment: 720-wide content on a 3072-byte pitch).
    pitch: u32,
    /// virtio_gpu format id the GEM bytes are laid out as.
    virtio_format: u32,
    /// Where the pointer sits inside the image (DRM_MODE_CURSOR2); 0, 0
    /// for a framebuffer made by ADDFB.
    hot_x: u32,
    hot_y: u32,
}

/// The cursor plane of the CRTC: the framebuffer it shows (0 = the
/// pointer is hidden) and where its hotspot is, in scanout pixels. The
/// position outlives a hide: the reference keeps it as crtc->cursor_x/y.
#[derive(Clone, Copy)]
struct CursorPlane {
    fb: u32,
    x: i32,
    y: i32,
}

struct DrmState {
    gems: BTreeMap<u32, Arc<GemObject>>,
    fbs: BTreeMap<u32, FbObject>,
    blobs: BTreeMap<u32, Vec<u8>>,
    /// virtio resource currently bound to scanout 0 (0 = the boot fbdev
    /// resource owned by the fbdev driver, or none after the CRTC was
    /// switched off).
    scanout_res: u32,
    /// Framebuffer the CRTC shows (0 = none). A DIRTYFB call updates its
    /// framebuffer on the planes showing it, as in the reference.
    scanout_fb: u32,
    /// Closed handles kept alive for their mappings, waiting for
    /// `gem_retire_pending` (see GemObject::handle_closed).
    retire_pending: BTreeSet<u32>,
    cursor: CursorPlane,
}

static DRM_STATE: Spinlock<DrmState> = Spinlock::new(DrmState {
    gems: BTreeMap::new(),
    fbs: BTreeMap::new(),
    blobs: BTreeMap::new(),
    scanout_res: 0,
    scanout_fb: 0,
    retire_pending: BTreeSet::new(),
    cursor: CursorPlane { fb: 0, x: 0, y: 0 },
});

static NEXT_GEM_ID: AtomicU32 = AtomicU32::new(1000);
static NEXT_FB_ID: AtomicU32 = AtomicU32::new(100);
static NEXT_BLOB_ID: AtomicU32 = AtomicU32::new(200);
static NEXT_VIRTIO_RES: AtomicU32 = AtomicU32::new(2); // 1 = fbdev fb

/// DRM fourcc -> virtio-gpu 2D format. Both describe the same memory
/// byte order; see the format table in virtio_cmd.rs.
fn virtio_format_for(fourcc: u32) -> Option<u32> {
    // Mirrors Linux virtio_gpu_translate_format (the fourcc char order
    // is MSB-first in the little-endian pixel word, the virtio enum
    // name likewise describes the pixel word MSB-first):
    //   XRGB8888 (X[31:24] R[23:16] G[15:8] B[7:0]) -> B8G8R8X8
    //   XBGR8888 (X[31:24] B[23:16] G[15:8] R[7:0]) -> R8G8B8X8
    // and the A-variants accordingly; the reversed-reading fourccs
    // (BGRX/BGRA) map to the mirrored constants.
    match fourcc {
        0x3432_5258 => Some(crate::drivers::gpu::virtio_cmd::format::B8G8R8X8_UNORM), // XRGB8888
        0x3432_5241 => Some(crate::drivers::gpu::virtio_cmd::format::B8G8R8A8_UNORM), // ARGB8888
        0x3432_4258 => Some(crate::drivers::gpu::virtio_cmd::format::R8G8B8X8_UNORM), // XBGR8888
        0x3432_4241 => Some(crate::drivers::gpu::virtio_cmd::format::R8G8B8A8_UNORM), // ABGR8888
        0x3432_5842 => Some(crate::drivers::gpu::virtio_cmd::format::X8R8G8B8_UNORM), // BGRX8888
        0x3432_4742 => Some(crate::drivers::gpu::virtio_cmd::format::A8R8G8B8_UNORM), // BGRA8888
        _ => None,
    }
}

// ============================================================================
// File operations (both DRM nodes share one ops table)
// ============================================================================

fn drmdev_read(_file: &crate::fs::file::File, _buf: &mut [u8]) -> isize {
    0 // EOF (no readable event stream yet)
}

fn drmdev_write(_file: &crate::fs::file::File, buf: &[u8]) -> isize {
    buf.len() as isize
}

/// File ops for /dev/dri/card0 and /dev/dri/renderD128.
pub static DRM_OPS: crate::fs::file::FileOps = crate::fs::file::FileOps::builder()
    .read(drmdev_read)
    .write(drmdev_write)
    .build();

/// True when the File is one of the /dev/dri nodes.
pub fn is_drm_file(file: &crate::fs::file::File) -> bool {
    match file.get_ops() {
        Some(ops) => core::ptr::eq(ops as *const _, &DRM_OPS as *const _),
        None => false,
    }
}

// --- prime (dma-buf style) file ------------------------------------------------

fn prime_read(_file: &crate::fs::file::File, _buf: &mut [u8]) -> isize {
    -25 // ENOTTY: dma-buf is mmap/DMABUF_IOCTL_SYNC only
}

fn prime_write(_file: &crate::fs::file::File, _buf: &[u8]) -> isize {
    -25
}

/// Close: drop the Arc<GemObject> the export stashed in private_data.
fn prime_close(file: &crate::fs::file::File) -> i32 {
    // private_data was installed by prime_handle_to_fd as
    // Box<Arc<GemObject>>; reconstruct and drop it once here.
    if let Some(ptr) = file.private_data_ptr() {
        file.clear_private_data();
        // The Box<Arc<GemObject>> the export stored (sole ref); the
        // reclaim crosses the audited INV-DRV-BOX edge.
        drop(crate::drivers::edges::box_take(ptr as *mut Arc<GemObject>));
        // This fd may have been the last holder besides the table of a
        // handle closed while mapped (INV-VMA-5): re-evaluate.
        gem_retire_pending();
    }
    0
}

/// lseek on a prime fd — Linux dma-buf parity (dma_buf_llseek): the
/// file position ranges over the buffer's bytes and SEEK_END yields the
/// buffer SIZE. The vendor kms-dri software winsys sizes every imported
/// gralloc buffer with lseek(fd, 0, SEEK_END) and fails the import
/// SILENTLY on -1 — with no lseek op the EGLImage path returned NULL
/// with no error ("eglCreateImageKHR failed, error EGL_SUCCESS"), RS
/// rendered into a shadow target, and every flipped GEM stayed zeroed
/// (the black-screen root cause).
fn prime_lseek(file: &crate::fs::file::File, offset: isize, whence: i32) -> isize {
    let Some(gem) = prime_file_gem(file) else { return -9 };
    let size = gem.size as i64;
    let cur = file.get_pos() as i64;
    let base = match whence {
        0 => 0,        // SEEK_SET
        1 => cur,      // SEEK_CUR
        2 => size,     // SEEK_END: the buffer size (dma-buf semantics)
        _ => return -22, // EINVAL
    };
    // checked_add: overflow answers EINVAL, not a panic.
    let target = match base.checked_add(offset as i64) {
        Some(v) => v,
        None => return -22, // EINVAL (dma_buf_llseek)
    };
    if target < 0 || target > size {
        return -22; // EINVAL (dma_buf_llseek)
    }
    let _ = file.set_pos(target as u64);
    target as isize
}

pub static PRIME_OPS: crate::fs::file::FileOps = crate::fs::file::FileOps::builder()
    .read(prime_read)
    .write(prime_write)
    .lseek(prime_lseek)
    .close(prime_close)
    .build();

/// True when the File is an exported DRM prime fd.
pub fn is_prime_file(file: &crate::fs::file::File) -> bool {
    match file.get_ops() {
        Some(ops) => core::ptr::eq(ops as *const _, &PRIME_OPS as *const _),
        None => false,
    }
}

/// fstat(2) for DRM files. Linux parity the importers depend on:
/// the /dev/dri nodes stat as character devices (rdev 226:0/226:128),
/// and an exported dma-buf (prime) fd stats as a REGULAR file whose
/// st_size is the backing buffer's size — gbm, Mesa's image-from-dmabuf
/// and the OH composer's DrmGemBuffer size and validate their mappings
/// through exactly that stat. Every anonymous-file stat path returned
/// None for these files before, so fstat answered EBADF and the
/// software EGLImage import of gralloc buffers bailed silently
/// ("eglCreateImageKHR failed, error EGL_SUCCESS" — RS renders into a
/// shadow target and the flipped GEMs stay zeroed/black).
pub fn drm_file_stat(file: &crate::fs::file::File, stat: &mut crate::fs::Stat) -> Option<i32> {
    if is_prime_file(file) {
        let gem = prime_file_gem(file)?;
        stat.st_dev = 0;
        stat.st_ino = gem.id as u64;
        stat.st_nlink = 1;
        stat.st_uid = 0;
        stat.st_gid = 0;
        stat.st_rdev = 0;
        stat.st_size = gem.size as i64;
        stat.st_blocks = gem.size as i64 / 512;
        stat.st_blksize = 4096;
        stat.set_regular_file();
        stat.st_mode |= 0o666;
        return Some(0);
    }
    if is_drm_file(file) {
        stat.st_dev = 0;
        stat.st_ino = 0;
        stat.st_nlink = 1;
        stat.st_uid = 0;
        stat.st_gid = 0;
        // Userspace makedev encoding of 226:0 (both nodes share it; the
        // minor only distinguishes renderD128, which nothing stats on).
        stat.st_rdev = ((DRM_MAJOR as u64 & 0xfff) << 8) | 0;
        stat.st_size = 0;
        stat.st_blocks = 0;
        stat.st_blksize = 4096;
        stat.set_char_device();
        stat.st_mode |= 0o666;
        return Some(0);
    }
    None
}

/// GEM object backing a prime fd.
fn prime_file_gem(file: &crate::fs::file::File) -> Option<Arc<GemObject>> {
    // private_data holds a Box<Arc<GemObject>> installed at export (the
    // one audited deref is the clone).
    let ptr = file.private_data_ptr()?;
    // Box<Arc<GemObject>> stored by the export path (INV-DRV-RAW edge).
    Some(crate::drivers::edges::raw_ref(ptr as *const Arc<GemObject>).clone())
}

// --- mapping references (INV-VMA-5) ------------------------------------------
//
// drm_gem_vm_open / drm_gem_vm_close: every VMA record that shows a GEM
// holds one reference on it. The backing is a kernel-heap block mapped
// into user space by physical address (gem_mmap_resolve), so the object
// must outlive every mapping: before these hooks a GEM_CLOSE freed the
// block while other processes still had it mapped, and their writes
// landed in whatever the allocator had reused it for (the wild-write
// family: ASCII bytes in pointer-bearing statics and in Task structs,
// firing once the display stack ran — 4 panics in 5 OH boots).

/// Grace interval before a closed handle with no mapping left is
/// released. VMA surgery (mprotect split, mremap, MAP_FIXED re-map)
/// removes a record and re-adds its pieces; a surgeon preempted between
/// the two steps reads zero references in between.
pub const RETIRE_GRACE_JIFFIES: u64 = crate::config::KERNEL_HZ as u64 / 10;

fn gem_vm_open(vma: &Vma) {
    gem_vma_ref(vma.vm_private() as u32);
}

fn gem_vm_close(vma: &Vma) {
    gem_vma_unref(vma.vm_private() as u32);
}

/// `vm_ops` of every DRM GEM mapping; `vm_private` is the GEM id.
pub static GEM_VM_OPS: VmaOps = VmaOps {
    open: gem_vm_open,
    close: gem_vm_close,
};

/// One more VMA record shows GEM `id`.
fn gem_vma_ref(id: u32) {
    let st = DRM_STATE.lock_irqsave();
    match st.gems.get(&id) {
        Some(gem) => {
            gem.vma_refs.fetch_add(1, Ordering::AcqRel);
            gem.idle_since.store(0, Ordering::Release);
        }
        None => {
            static MISSED: AtomicU32 = AtomicU32::new(0);
            if MISSED.fetch_add(1, Ordering::Relaxed) < 8 {
                crate::pr_err!(
                    "drm: VMA shows GEM {} but no such entry — its backing is already released",
                    id
                );
            }
        }
    }
}

/// One VMA record showing GEM `id` went away. May run in any context
/// (the manager's drop at exit_mmap, munmap, split surgery): it only
/// accounts; the release itself is gem_retire_pending's.
fn gem_vma_unref(id: u32) {
    let mut st = DRM_STATE.lock_irqsave();
    let Some(gem) = st.gems.get(&id) else {
        static MISSED: AtomicU32 = AtomicU32::new(0);
        if MISSED.fetch_add(1, Ordering::Relaxed) < 8 {
            crate::pr_err!("drm: VMA stopped showing GEM {} but no such entry", id);
        }
        return;
    };
    if gem.vma_refs.load(Ordering::Acquire) == 0 {
        static UNDERFLOW: AtomicU32 = AtomicU32::new(0);
        if UNDERFLOW.fetch_add(1, Ordering::Relaxed) < 8 {
            crate::pr_err!("drm: GEM {} mapping reference underflow", id);
        }
        return;
    }
    if gem.vma_refs.fetch_sub(1, Ordering::AcqRel) == 1
        && gem.handle_closed.load(Ordering::Acquire)
    {
        gem.idle_since
            .store(crate::drivers::timer::get_jiffies(), Ordering::Release);
        st.retire_pending.insert(id);
        RETIRE_HAS_PENDING.store(true, Ordering::Relaxed);
    }
}

/// Release closed handles whose mappings are all gone (for the grace
/// interval) and that no prime fd or framebuffer holds. Process context
/// only: GemObject::drop talks to the device and frees heap.
///
/// Callers on non-DRM paths (munmap) pay one relaxed load while nothing
/// is pending.
static RETIRE_HAS_PENDING: AtomicBool = AtomicBool::new(false);

pub fn gem_retire_pending() {
    if !RETIRE_HAS_PENDING.load(Ordering::Relaxed) {
        return;
    }
    let mut retired: Vec<Arc<GemObject>> = Vec::new();
    {
        let mut st = DRM_STATE.lock_irqsave();
        if st.retire_pending.is_empty() {
            RETIRE_HAS_PENDING.store(false, Ordering::Relaxed);
            return;
        }
        let now = crate::drivers::timer::get_jiffies();
        let candidates: Vec<u32> = st.retire_pending.iter().copied().collect();
        for id in candidates {
            let ready = match st.gems.get(&id) {
                Some(gem) => {
                    let idle = gem.idle_since.load(Ordering::Acquire);
                    gem.vma_refs.load(Ordering::Acquire) == 0
                        && idle != 0
                        && now.saturating_sub(idle) >= RETIRE_GRACE_JIFFIES
                        && Arc::strong_count(gem) == 1
                }
                None => false,
            };
            if ready {
                st.retire_pending.remove(&id);
                if let Some(gem) = st.gems.remove(&id) {
                    retired.push(gem);
                }
            }
        }
        if st.retire_pending.is_empty() {
            RETIRE_HAS_PENDING.store(false, Ordering::Relaxed);
        }
    }
    drop(retired);
}

// ============================================================================
// uaccess helpers
// ============================================================================

/// Copy `size` bytes from user `arg`, zero-padded/extended into a fixed
/// stack buffer of N bytes. Returns None on EFAULT.
fn copy_in<const N: usize>(arg: usize, size: usize) -> Option<[u8; N]> {
    let n = size.min(N);
    let mut buf = [0u8; N];
    if n == 0 {
        return Some(buf);
    }
    if !crate::arch::uaccess::access_ok(arg, n) {
        return None;
    }
    if crate::arch::uaccess_safe::copy_in(&mut buf[..n], arg) != 0 {
        return None;
    }
    Some(buf)
}

/// Copy `size` bytes of a fixed buffer out to user `arg`.
fn copy_out<const N: usize>(arg: usize, buf: &[u8; N], size: usize) -> bool {
    let n = size.min(N);
    if n == 0 {
        return true;
    }
    if !crate::arch::uaccess::access_ok(arg, n) {
        return false;
    }
    crate::arch::uaccess_safe::copy_out(arg, &buf[..n]) == 0
}

/// Byte-image view of a u32 id array for the copy_out path (the u32
/// arrays are plain ids; the byte relabeling is layout-only).
mod bytemod {
    pub fn u32_slice_as_bytes(v: &[u32]) -> &[u8] {
        // [u32] and its byte image have identical size/align
        // requirements; the relabel crosses the audited INV-DRV-SLICE
        // edge and borrows v's own lifetime.
        crate::drivers::edges::slice_u8(v.as_ptr() as *const u8, v.len() * 4)
    }
}

fn rdu32(b: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes(b[off..off + 4].try_into().unwrap())
}
fn wru32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_ne_bytes());
}
fn rdu64(b: &[u8], off: usize) -> u64 {
    u64::from_ne_bytes(b[off..off + 8].try_into().unwrap())
}
fn wru64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_ne_bytes());
}

// ============================================================================
// DRM ioctl implementation
// ============================================================================

/// Handle a DRM ioctl on a /dev/dri node.
pub fn drm_ioctl(request: u32, arg: usize) -> i64 {
    // A handle closed while mapped outlives its mappings only until the
    // next re-evaluation (INV-VMA-5): retire what the grace interval has
    // released.
    gem_retire_pending();
    let ret = drm_ioctl_inner(request, arg);
    trace_seq(request, ret);
    trace_ioctl(request, ret);
    ret
}

// ============================================================================
// Console tracing (bring-up): first use of each ioctl plus throttled
// counters, so the composer's DRM handshake is visible on serial (hilog
// never reaches the console on this image).
// ============================================================================

// ============================================================================
// Full-sequence trace: the Mesa/EGL/composer handshake is a few dozen
// ioctls at most; per-category counters cannot show WHERE it stops. Log
// the first 128 ioctls on any /dev/dri node verbatim (pid + request +
// ret), then keep logging up to 16 DISTINCT request numbers never seen
// before (Mesa probes several driver-private ioctls mid-sequence).
// ============================================================================

static SEQ_N: AtomicU32 = AtomicU32::new(0);
static SEQ_SEEN_REQS: [AtomicU32; 16] = [
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
];
static SEQ_SEEN_N: AtomicU32 = AtomicU32::new(0);

fn trace_seq(request: u32, ret: i64) {
    let pid = crate::process::current_pid();
    let n = SEQ_N.fetch_add(1, Ordering::Relaxed);
    if n < 128 {
        crate::pr_warn!("drm[{}] ioctl#{n} {:#x} -> {}", pid, request, ret);
        return;
    }
    // Past the window: only first sightings of a NEW request number —
    // an unseen probe is the next thing to implement.
    for slot in SEQ_SEEN_REQS.iter() {
        if slot.load(Ordering::Relaxed) == request {
            return;
        }
    }
    let idx = SEQ_SEEN_N.fetch_add(1, Ordering::Relaxed) as usize;
    if idx < SEQ_SEEN_REQS.len() {
        SEQ_SEEN_REQS[idx].store(request, Ordering::Relaxed);
        crate::pr_warn!("drm[{}] new-req {:#x} -> {} (after #{} ioctls)", pid, request, ret, n);
    }
}
static TRACE_COUNTS: [AtomicU32; 8] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];
const T_RES: usize = 0; // GETRESOURCES-family (crtc/encoder/connector/plane/props)
const T_DUMB: usize = 1; // CREATE_DUMB
const T_EXPORT: usize = 2; // PRIME_HANDLE_TO_FD
const T_IMPORT: usize = 3; // PRIME_FD_TO_HANDLE
const T_FB: usize = 4; // ADDFB2
const T_ATOMIC: usize = 5; // ATOMIC
const T_VBLANK: usize = 6; // WAIT_VBLANK
const T_UNHANDLED: usize = 7; // ENOTTY answers

fn trace_ioctl(request: u32, ret: i64) {
    let (slot, name) = match request {
        DRM_IOCTL_VERSION => {
            // VERSION is every DRM client's first ioctl — an effective
            // "node open" marker. First 8 callers with pid.
            static VTRACE: AtomicU32 = AtomicU32::new(0);
            let v = VTRACE.fetch_add(1, Ordering::Relaxed);
            if v < 8 {
                crate::pr_warn!(
                    "drm: VERSION probe #{} pid={} (ret {})",
                    v,
                    crate::process::current_pid(),
                    ret
                );
            }
            return;
        }
        DRM_IOCTL_MODE_GETRESOURCES
        | DRM_IOCTL_MODE_GETCRTC
        | DRM_IOCTL_MODE_GETENCODER
        | DRM_IOCTL_MODE_GETCONNECTOR
        | DRM_IOCTL_MODE_GETPROPERTY
        | DRM_IOCTL_MODE_OBJ_GETPROPERTIES
        | DRM_IOCTL_MODE_GETPLANERESOURCES
        | DRM_IOCTL_MODE_GETPLANE
        | DRM_IOCTL_MODE_CREATEPROPBLOB => (T_RES, "enum"),
        DRM_IOCTL_MODE_CREATE_DUMB => (T_DUMB, "create_dumb"),
        DRM_IOCTL_PRIME_HANDLE_TO_FD | DRM_IOCTL_PRIME_HANDLE_TO_FD_12 => (T_EXPORT, "prime_export"),
        DRM_IOCTL_PRIME_FD_TO_HANDLE | DRM_IOCTL_PRIME_FD_TO_HANDLE_12 => (T_IMPORT, "prime_import"),
        DRM_IOCTL_MODE_ADDFB2 | DRM_IOCTL_MODE_ADDFB => (T_FB, "addfb"),
        DRM_IOCTL_MODE_ATOMIC | DRM_IOCTL_MODE_PAGE_FLIP => (T_ATOMIC, "atomic"),
        DRM_IOCTL_WAIT_VBLANK => (T_VBLANK, "wait_vblank"),
        DRM_IOCTL_MODE_SETCRTC | DRM_IOCTL_MODE_DIRTYFB | DRM_IOCTL_SET_CLIENT_CAP => return,
        _ if ret == -25 => (T_UNHANDLED, "ENOTTY"),
        _ => return,
    };
    let n = TRACE_COUNTS[slot].fetch_add(1, Ordering::Relaxed);
    if n == 0 {
        if slot == T_UNHANDLED {
            // Include the raw request: the OH bring-up needs the exact
            // ioctl number userspace asked for (e.g. Mesa's gbm/EGL path
            // probing a driver-specific ioctl before falling back).
            crate::pr_warn!("drm: first ENOTTY request={:#x} (ret {})", request, ret);
        } else {
            crate::pr_warn!("drm: first {} (ret {})", name, ret);
        }
    } else if slot == T_ATOMIC && n % 100 == 0 {
        crate::pr_warn!("drm: atomic commits so far: {}", n + 1);
    } else if slot == T_DUMB && n % 50 == 0 {
        crate::pr_warn!("drm: dumb buffers so far: {}", n + 1);
    }
    if ret < 0 && ret != -25 && n < 8 {
        crate::pr_warn!("drm: {} failed ret={}", name, ret);
    }
}

fn drm_ioctl_inner(request: u32, arg: usize) -> i64 {
    match request {
        DRM_IOCTL_VERSION => drm_version(arg),
        DRM_IOCTL_SET_VERSION => 0, // accept whatever; nothing reads it back
        DRM_IOCTL_GET_CAP => drm_get_cap(arg),
        DRM_IOCTL_SET_CLIENT_CAP => drm_set_client_cap(arg),
        DRM_IOCTL_SET_MASTER | DRM_IOCTL_DROP_MASTER => 0, // single-client system
        DRM_IOCTL_AUTH_MAGIC => {
            // The IMAGE's libdrm (vendor libdisplay_composer_vendor's
            // chipset-sdk libdrm.so, drmIsMaster @0xd690) is OH-patched:
            // it probes with a single AUTH_MAGIC ioctl carrying magic 0
            // and reports master ONLY when the ioctl SUCCEEDS
            // (errno EINTR/EAGAIN retry, everything else -> not master).
            // Upstream libdrm instead expects EINVAL-as-master; answering
            // EINVAL here made DrmDevice::Init() fail at its
            // "is not master" check and the composer never enumerated
            // displays. Single-client DRM: accept every auth.
            0
        }
        DRM_IOCTL_GEM_CLOSE | DRM_IOCTL_GEM_CLOSE_8B => gem_close(rdu32_or(arg)),
        DRM_IOCTL_PRIME_HANDLE_TO_FD => prime_handle_to_fd(arg, 16),
        DRM_IOCTL_PRIME_HANDLE_TO_FD_12 => prime_handle_to_fd(arg, 12),
        DRM_IOCTL_PRIME_FD_TO_HANDLE => prime_fd_to_handle(arg, 16),
        DRM_IOCTL_PRIME_FD_TO_HANDLE_12 => prime_fd_to_handle(arg, 12),
        DRM_IOCTL_WAIT_VBLANK => wait_vblank(arg),
        DRM_IOCTL_MODE_GETRESOURCES => get_resources(arg),
        DRM_IOCTL_MODE_GETCRTC => get_crtc(arg),
        DRM_IOCTL_MODE_SETCRTC => set_crtc(arg),
        DRM_IOCTL_MODE_GETENCODER => get_encoder(arg),
        DRM_IOCTL_MODE_GETCONNECTOR => get_connector(arg),
        DRM_IOCTL_MODE_GETPROPERTY => get_property(arg),
        DRM_IOCTL_MODE_OBJ_GETPROPERTIES => obj_get_properties(arg),
        DRM_IOCTL_MODE_SETPROPERTY => 0, // DPMS et al: accept
        DRM_IOCTL_MODE_GETPROPBLOB => get_prop_blob(arg),
        DRM_IOCTL_MODE_ADDFB => addfb(arg),
        DRM_IOCTL_MODE_ADDFB2 => addfb2(arg),
        DRM_IOCTL_MODE_RMFB | DRM_IOCTL_MODE_RMFB_LIBDRM => rmfb(rdu32_or(arg)),
        DRM_IOCTL_MODE_PAGE_FLIP | DRM_IOCTL_MODE_PAGE_FLIP_LIBDRM => page_flip(arg),
        DRM_IOCTL_MODE_DIRTYFB => dirty_fb(arg),
        DRM_IOCTL_MODE_CREATE_DUMB => create_dumb(arg),
        DRM_IOCTL_MODE_MAP_DUMB => map_dumb(arg),
        DRM_IOCTL_MODE_DESTROY_DUMB => gem_close(rdu32_or(arg)),
        DRM_IOCTL_MODE_CURSOR => mode_cursor(arg, 28),
        DRM_IOCTL_MODE_CURSOR2 => mode_cursor(arg, 36),
        DRM_IOCTL_MODE_GETPLANERESOURCES => get_plane_resources(arg),
        DRM_IOCTL_MODE_GETPLANE => get_plane(arg),
        DRM_IOCTL_MODE_ATOMIC => mode_atomic(arg),
        DRM_IOCTL_MODE_CREATEPROPBLOB => create_prop_blob(arg),
        DRM_IOCTL_MODE_DESTROYPROPBLOB => destroy_prop_blob(rdu32_or(arg)),
        DRM_IOCTL_VIRTGPU_GETPARAM => virtgpu_getparam(arg),
        _ => -25, // ENOTTY
    }
}

/// DRM_IOCTL_VIRTGPU_GETPARAM (0xc0106443) — the first ioctl Mesa's
/// virtio_gpu dri driver issues after the loader picks it via the
/// DRM_IOCTL_VERSION name. The QEMU device here has no virgl/3D, so
/// Linux reports 0 for every parameter and Mesa's virtio_gpu screen
/// create fails cleanly, which is what routes gbm/EGL onto the
/// kms_swrast (llvmpipe + dumb-buffer) fallback — the reference
/// kernel's software-rendering path. Answering ENOTTY instead made
/// gbm's driver attempt die without the swrast retry (boot u7:
/// ENOTTY -> RS munmaps its 57MB Mesa image -> one card0 re-open ->
/// silence).
///
/// struct drm_virtgpu_getparam { __u64 param; __u64 value; } — param in,
/// value out, 0 on success; unknown param -> EINVAL (Linux).
fn virtgpu_getparam(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<16>(arg, 16) else { return -14 };
    let param = rdu64(&b, 0);
    // VIRTGPU_PARAM_* (include/uapi/drm/virtgpu_drm.h). Linux's
    // virtio_gpu_getparam answers every param in the enum with 0 on a
    // 2D-only device (no virgl/crossven): 1 3D_FEATURES, 2 CAPSET_MIN_,
    // 3 RESOURCE_BASE_BUSY, 4 HOST_VISIBLE, 5 CROSS_DEVICE, 6 CONTEXT_
    // INIT, 7 SUPPORTED_CAPSET_IDS (mask 0), 8 CAPSET_MAX_FIXUPS, 9
    // BLOB_MEM, 10 HOST_VISIBLE_DEBUG, 11 CONTEXT_GROWABLE, 12 CAPSET_
    // MASK. u13 trace: Mesa probes 1..6 then 7; the old list lacked 7
    // and answered EINVAL where Linux says "param known, value 0".
    if !(1..=12).contains(&param) {
        return -22; // EINVAL: unknown param number
    }
    wru64(&mut b, 8, 0);
    if !copy_out(arg, &b, 16) {
        return -14;
    }
    0
}

/// Read a lone u32 ioctl argument (RMFB, GEM_CLOSE, DESTROY_DUMB...).
fn rdu32_or(arg: usize) -> u32 {
    match crate::arch::uaccess::access_ok(arg, 4)
        .then(|| crate::arch::uaccess_safe::read_user::<u32>(arg))
    {
        Some(Some(v)) => v,
        _ => 0,
    }
}

fn drm_version(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<64>(arg, 64) else { return -14 };
    // Driver name must be "virtio_gpu": libdrm/Mesa's loader maps the
    // kernel driver name onto the image's virtio_gpu_dri.so (with a
    // kms_swrast fallback) — this is what the reference Linux 6.6
    // virtio-gpu reports and what gbm's "failed to get driver name for
    // fd" path matches on. Anything else leaves EGL without a driver.
    let name = b"virtio_gpu\0";
    let date = b"20261014\0";
    let desc = b"virtio-gpu DRM/KMS (rux)\0";

    let name_len = rdu64(&b, 16) as usize;
    let name_ptr = rdu64(&b, 24) as usize;
    let date_len = rdu64(&b, 32) as usize;
    let date_ptr = rdu64(&b, 40) as usize;
    let desc_len = rdu64(&b, 48) as usize;
    let desc_ptr = rdu64(&b, 56) as usize;

    wru32(&mut b, 0, 1); // major
    wru32(&mut b, 4, 4); // minor
    wru32(&mut b, 8, 0); // patch

    // copy strings (truncated to the caller's buffers)
    if name_ptr != 0 && name_len > 0 {
        let n = name.len().min(name_len);
        if !crate::arch::uaccess::access_ok(name_ptr, n) {
            return -14;
        }
        // SAFETY: name_ptr validated.
        if crate::arch::uaccess_safe::copy_out(name_ptr, &name[..n]) != 0 {
            return -14;
        }
    }
    if date_ptr != 0 && date_len > 0 {
        let n = date.len().min(date_len);
        if !crate::arch::uaccess::access_ok(date_ptr, n) {
            return -14;
        }
        if crate::arch::uaccess_safe::copy_out(date_ptr, &date[..n]) != 0 {
            return -14;
        }
    }
    if desc_ptr != 0 && desc_len > 0 {
        let n = desc.len().min(desc_len);
        if !crate::arch::uaccess::access_ok(desc_ptr, n) {
            return -14;
        }
        if crate::arch::uaccess_safe::copy_out(desc_ptr, &desc[..n]) != 0 {
            return -14;
        }
    }
    wru64(&mut b, 16, name.len() as u64);
    wru64(&mut b, 32, date.len() as u64);
    wru64(&mut b, 48, desc.len() as u64);

    if !copy_out(arg, &b, 64) {
        return -14;
    }
    0
}

fn drm_get_cap(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<16>(arg, 16) else { return -14 };
    let cap = rdu64(&b, 0);
    let val = match cap {
        DRM_CAP_DUMB_BUFFER | DRM_CAP_VBLANK_HIGH_CRTC => 1,
        DRM_CAP_PRIME => DRM_PRIME_CAPS,
        DRM_CAP_CURSOR_WIDTH | DRM_CAP_CURSOR_HEIGHT => 64,
        _ => return -22, // EINVAL: unknown capability
    };
    wru64(&mut b, 8, val);
    if !copy_out(arg, &b, 16) {
        return -14;
    }
    0
}

fn drm_set_client_cap(arg: usize) -> i64 {
    let Some(b) = copy_in::<16>(arg, 16) else { return -14 };
    let cap = rdu64(&b, 0);
    match cap {
        DRM_CLIENT_CAP_UNIVERSAL_PLANES | DRM_CLIENT_CAP_ATOMIC => 0,
        _ => -22, // EINVAL (Linux returns EOPNOTSUPP for unknown caps)
    }
}

// --- resources ------------------------------------------------------------

/// GETRESOURCES: one CRTC, one encoder, one connector (no fbs listed).
fn get_resources(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<64>(arg, 64) else { return -14 };
    let crtcs: [u32; 1] = [OBJ_CRTC];
    let connectors: [u32; 1] = [OBJ_CONNECTOR];
    let encoders: [u32; 1] = [OBJ_ENCODER];

    let crtc_ptr = rdu64(&b, 8) as usize;
    let conn_ptr = rdu64(&b, 16) as usize;
    let enc_ptr = rdu64(&b, 24) as usize;
    let n_crtc = rdu32(&b, 36);
    let n_conn = rdu32(&b, 40);
    let n_enc = rdu32(&b, 44);

    if n_crtc > 0 && crtc_ptr != 0 {
        let n = (n_crtc as usize).min(crtcs.len());
        if !crate::arch::uaccess::access_ok(crtc_ptr, n * 4) {
            return -14;
        }
        if crate::arch::uaccess_safe::copy_out(
            crtc_ptr,
            crate::safety::bytes::bytes_of(&crtcs)[..n * 4].as_ref(),
        ) != 0 {
            return -14;
        }
    }
    if n_conn > 0 && conn_ptr != 0 {
        let n = (n_conn as usize).min(connectors.len());
        if !crate::arch::uaccess::access_ok(conn_ptr, n * 4) {
            return -14;
        }
        let conn_bytes: &[u8] = bytemod::u32_slice_as_bytes(&connectors[..n]);
        if crate::arch::uaccess_safe::copy_out(conn_ptr, conn_bytes) != 0 {
            return -14;
        }
    }
    if n_enc > 0 && enc_ptr != 0 {
        let n = (n_enc as usize).min(encoders.len());
        if !crate::arch::uaccess::access_ok(enc_ptr, n * 4) {
            return -14;
        }
        let enc_bytes: &[u8] = bytemod::u32_slice_as_bytes(&encoders[..n]);
        if crate::arch::uaccess_safe::copy_out(enc_ptr, enc_bytes) != 0 {
            return -14;
        }
    }

    wru32(&mut b, 32, 0); // count_fbs
    wru32(&mut b, 36, crtcs.len() as u32);
    wru32(&mut b, 40, connectors.len() as u32);
    wru32(&mut b, 44, encoders.len() as u32);
    wru32(&mut b, 48, 0); // min_width
    wru32(&mut b, 52, 8192); // max_width
    wru32(&mut b, 56, 0); // min_height
    wru32(&mut b, 60, 8192); // max_height
    if !copy_out(arg, &b, 64) {
        return -14;
    }
    0
}

/// GETCRTC: the fixed mode and the framebuffer on the CRTC, if any.
fn get_crtc(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<104>(arg, 104) else { return -14 };
    let mode = current_mode();
    let fb_id = DRM_STATE.lock_irqsave().scanout_fb;
    wru32(&mut b, 12, OBJ_CRTC); // crtc_id
    wru32(&mut b, 16, fb_id);
    wru32(&mut b, 28, 0); // gamma_size
    wru32(&mut b, 32, 1); // mode_valid
    let _ = crate::safety::bytes::write_at(&mut b, 36, mode);
    if !copy_out(arg, &b, 104) {
        return -14;
    }
    0
}

/// SETCRTC (drm_mode_setcrtc): a legacy modeset, a change of the
/// framebuffer without one, or — no framebuffer and no mode — the CRTC
/// switched off. Until 2026-12-09 this only looked at the mode and
/// answered 0: the framebuffer was never brought to the host, so an X
/// server on the modesetting driver with ShadowFB (which shows its first
/// frame here and every later one through DIRTYFB, and never flips) left
/// the scanout on the boot framebuffer.
///
/// struct drm_mode_crtc (uapi): set_connectors_ptr(0) count_connectors(8)
/// crtc_id(12) fb_id(16) x(20) y(24) gamma_size(28) mode_valid(32) mode(36).
fn set_crtc(arg: usize) -> i64 {
    let Some(b) = copy_in::<104>(arg, 104) else { return -14 };
    let count_connectors = rdu32(&b, 8);
    let fb_id = rdu32(&b, 16);
    let x = rdu32(&b, 20);
    let y = rdu32(&b, 24);
    let mode_valid = rdu32(&b, 32);
    if rdu32(&b, 12) != OBJ_CRTC {
        return -2; // ENOENT: unknown CRTC
    }
    // Plane source offsets are 16.16.
    if x & 0xffff_0000 != 0 || y & 0xffff_0000 != 0 {
        return -34; // ERANGE
    }
    let mut fb_id = fb_id;
    if mode_valid == 0 && fb_id == 0 {
        if count_connectors != 0 {
            return -22; // connectors without a mode or a framebuffer
        }
        return disable_crtc();
    }
    if mode_valid != 0 && fb_id == u32::MAX {
        // -1: set the mode with the framebuffer already bound.
        fb_id = DRM_STATE.lock_irqsave().scanout_fb;
        if fb_id == 0 {
            return -22; // the CRTC has no framebuffer
        }
    }
    let Some(fb) = fb_to_show(fb_id).ok() else {
        return -2; // ENOENT: unknown framebuffer
    };
    if mode_valid != 0 {
        // The display has one mode.
        let req_h = u16::from_ne_bytes(b[36 + 4..36 + 6].try_into().unwrap()) as u32;
        // drm_mode_modeinfo field order (uapi): clock, hdisplay, hsync_start,
        // hsync_end, htotal, hskew, vdisplay... — vdisplay is +14, NOT +10
        // (+10 is htotal). Reading htotal here rejected every non-square
        // native mode with EINVAL: gdm's Xorg (1280x800, vdisplay 800 vs
        // htotal 1360) died in "modeset(0): failed to set mode" and the
        // greeter retry-looped 11 times per attempt (gdm-hunt, 2026-11-16).
        let req_v = u16::from_ne_bytes(b[36 + 14..36 + 16].try_into().unwrap()) as u32;
        let cur = current_mode();
        if req_h != cur.hdisplay as u32 || req_v != cur.vdisplay as u32 {
            return -22; // EINVAL: only the native mode is supported
        }
        // The framebuffer must cover the mode at (x, y) (drm_crtc_check_viewport).
        if x.saturating_add(req_h) > fb.width || y.saturating_add(req_v) > fb.height {
            return -28; // ENOSPC
        }
        if count_connectors == 0 {
            return -22; // a mode without connectors
        }
    }
    if count_connectors != 0 {
        if mode_valid == 0 || count_connectors > 1 {
            // The connector count cannot exceed what the device has.
            return -22;
        }
        let connectors_ptr = rdu64(&b, 0) as usize;
        let connector = match crate::arch::uaccess::access_ok(connectors_ptr, 4)
            .then(|| crate::arch::uaccess_safe::read_user::<u32>(connectors_ptr))
        {
            Some(Some(id)) => id,
            _ => return -14,
        };
        if connector != OBJ_CONNECTOR {
            return -2; // ENOENT: unknown connector
        }
    }
    present_rect(fb_id, &fb, fb.full(), mode_valid != 0)
}

/// Switch the CRTC off: the plane shows no framebuffer, which the device
/// is told by a SET_SCANOUT naming resource 0 (the reference's
/// virtio_gpu_primary_plane_update without a framebuffer).
fn disable_crtc() -> i64 {
    match crate::drivers::gpu::with_gpu_device(|gpu| gpu.disable_scanout(0)) {
        Some(true) => {
            let mut st = DRM_STATE.lock_irqsave();
            st.scanout_res = 0;
            st.scanout_fb = 0;
            0
        }
        Some(false) => -5,  // EIO
        None => -19,        // ENODEV
    }
}

fn get_encoder(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<20>(arg, 20) else { return -14 };
    wru32(&mut b, 0, OBJ_ENCODER);
    wru32(&mut b, 4, DRM_MODE_ENCODER_DSI);
    wru32(&mut b, 8, 0); // crtc_id (attached later by atomic commit)
    wru32(&mut b, 12, 1); // possible_crtcs: CRTC index 0
    wru32(&mut b, 16, 1); // possible_clones
    if !copy_out(arg, &b, 20) {
        return -14;
    }
    0
}

/// GETCONNECTOR: connected DSI panel with the fixed mode and the
/// possible encoder.
fn get_connector(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<80>(arg, 80) else { return -14 };
    let enc_ptr = rdu64(&b, 0) as usize;
    let modes_ptr = rdu64(&b, 8) as usize;
    let n_enc = rdu32(&b, 40);
    let n_modes = rdu32(&b, 32);

    let encoders: [u32; 1] = [OBJ_ENCODER];
    let mode = current_mode();

    if n_enc > 0 && enc_ptr != 0 {
        let n = (n_enc as usize).min(encoders.len());
        if !crate::arch::uaccess::access_ok(enc_ptr, n * 4) {
            return -14;
        }
        // SAFETY: ptr validated.
        let enc_bytes: &[u8] = bytemod::u32_slice_as_bytes(&encoders[..n]);
        if crate::arch::uaccess_safe::copy_out(enc_ptr, enc_bytes) != 0 {
            return -14;
        }
    }
    if n_modes > 0 && modes_ptr != 0 {
        let n = (n_modes as usize).min(1);
        const MODEINFO_SZ: usize = core::mem::size_of::<DrmModeInfo>();
        if !crate::arch::uaccess::access_ok(modes_ptr, n * MODEINFO_SZ) {
            return -14;
        }
        for i in 0..n {
            if crate::arch::uaccess_safe::copy_out_t(modes_ptr + i * MODEINFO_SZ, &mode) != 0 {
                return -14;
            }
        }
    }

    wru32(&mut b, 32, 1); // count_modes
    wru32(&mut b, 36, 0); // count_props
    wru32(&mut b, 40, 1); // count_encoders
    wru32(&mut b, 44, OBJ_ENCODER); // encoder_id
    wru32(&mut b, 48, OBJ_CONNECTOR); // connector_id
    wru32(&mut b, 52, DRM_MODE_CONNECTOR_DSI);
    wru32(&mut b, 56, 1); // connector_type_id
    wru32(&mut b, 60, DRM_MODE_CONNECTED);
    wru32(&mut b, 64, 72); // mm_width
    wru32(&mut b, 68, 128); // mm_height
    wru32(&mut b, 72, 0); // subpixel
    wru32(&mut b, 76, 0); // pad
    if !copy_out(arg, &b, 80) {
        return -14;
    }
    0
}

fn get_plane_resources(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<16>(arg, 16) else { return -14 };
    let ptr = rdu64(&b, 0) as usize;
    let n = rdu32(&b, 8);
    let planes: [u32; 1] = [OBJ_PLANE];
    if n > 0 && ptr != 0 {
        if !crate::arch::uaccess::access_ok(ptr, 4) {
            return -14;
        }
        if crate::arch::uaccess_safe::copy_out(ptr, bytemod::u32_slice_as_bytes(&planes[..1])) != 0 {
            return -14;
        }
    }
    wru32(&mut b, 8, planes.len() as u32);
    if !copy_out(arg, &b, 16) {
        return -14;
    }
    0
}

/// Formats advertised on the primary plane (32-bit RGB fourccs).
/// XBGR8888 must be listed: the gralloc's FB-path allocation converts
/// PIXEL_FMT_BGRX_8888 to DRM_FORMAT_XBGR8888 (DrmAllocator::Allocate
/// forces that format for HBM_USE_MEM_FB buffers), and the composer
/// hands those buffers to ADDFB2 on the primary plane.
const PLANE_FORMATS: [u32; 5] = [
    0x3432_5241, // ARGB8888
    0x3432_5258, // XRGB8888
    0x3432_4241, // ABGR8888 (RGBA_8888)
    0x3432_4742, // BGRA8888
    0x3432_4258, // XBGR8888 (BGRX_8888, gralloc FB buffers)
];

fn get_plane(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<32>(arg, 32) else { return -14 };
    wru32(&mut b, 0, OBJ_PLANE); // plane_id
    wru32(&mut b, 4, 0); // crtc_id
    wru32(&mut b, 8, 0); // fb_id
    wru32(&mut b, 12, 1); // possible_crtcs: bit 0
    wru32(&mut b, 16, 0); // gamma_size
    wru32(&mut b, 20, PLANE_FORMATS.len() as u32);
    let ptr = rdu64(&b, 24) as usize;
    if ptr != 0 {
        if !crate::arch::uaccess::access_ok(ptr, PLANE_FORMATS.len() * 4) {
            return -14;
        }
        // SAFETY: ptr validated.
        if crate::arch::uaccess_safe::copy_out(ptr, bytemod::u32_slice_as_bytes(PLANE_FORMATS.as_slice())) != 0 {
            return -14;
        }
    }
    if !copy_out(arg, &b, 32) {
        return -14;
    }
    0
}

// --- properties ------------------------------------------------------------

/// Property lists per object.
fn props_for_obj(obj_id: u32) -> Option<Vec<PropDesc>> {
    if obj_id == OBJ_CRTC {
        Some(crtc_props().to_vec())
    } else if obj_id == OBJ_CONNECTOR {
        Some(connector_props().to_vec())
    } else if obj_id == OBJ_PLANE {
        let mut v = plane_props().to_vec();
        v.push(plane_name_prop());
        Some(v)
    } else {
        None
    }
}

/// OBJ_GETPROPERTIES: (prop_id, value) pairs for one object.
fn obj_get_properties(arg: usize) -> i64 {
    const N: usize = 32;
    let Some(b) = copy_in::<N>(arg, N) else { return -14 };
    let props_ptr = rdu64(&b, 0) as usize;
    let values_ptr = rdu64(&b, 8) as usize;
    let count = rdu32(&b, 16) as usize;
    let obj_id = rdu32(&b, 20);

    let Some(props) = props_for_obj(obj_id) else { return -22 };
    let total = props.len();
    let n = count.min(total);
    static OGP_TRACE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    if OGP_TRACE.fetch_add(1, Ordering::Relaxed) < 4 {
        crate::pr_info!(
            "drm: obj_getprops obj={} count={} n={} first_id={} props_ptr={:#x}",
            obj_id,
            count,
            n,
            props.first().map(|p| p.prop_id).unwrap_or(0),
            props_ptr
        );
    }
    if n > 0 && props_ptr != 0 && values_ptr != 0 {
        if !crate::arch::uaccess::access_ok(props_ptr, n * 4)
            || !crate::arch::uaccess::access_ok(values_ptr, n * 8)
        {
            return -14;
        }
        for i in 0..n {
            let pid = props[i].prop_id.to_ne_bytes();
            if !crate::arch::uaccess_safe::write_user(props_ptr + i * 4, props[i].prop_id) {
                return -14;
            }
            if !crate::arch::uaccess_safe::write_user(values_ptr + i * 8, props[i].value) {
                return -14;
            }
        }
    }
    // Update ONLY count_props (and echo obj_id) in the caller's struct —
    // libdrm's two-phase protocol re-issues the ioctl with the same
    // struct; overwriting the pointer fields with zeros (a fresh reply
    // buffer did exactly that) made the second call pass NULL arrays.
    let mut b = b;
    wru32(&mut b, 16, total as u32);
    wru32(&mut b, 20, obj_id);
    if !copy_out(arg, &b, N) {
        return -14;
    }
    0
}

/// GETPROPERTY: full description of one property.
fn get_property(arg: usize) -> i64 {
    const N: usize = 64;
    let Some(mut b) = copy_in::<N>(arg, N) else { return -14 };
    let prop_id = rdu32(&b, 16);
    let Some(props) = props_for_obj_by_prop(prop_id) else { return -22 };

    let values_ptr = rdu64(&b, 0) as usize;
    let enums_ptr = rdu64(&b, 8) as usize;

    let mut name = [0u8; 32];
    let nb = props.name.len().min(31);
    name[..nb].copy_from_slice(&props.name.as_bytes()[..nb]);

    let mut vals: Vec<u64> = Vec::new();
    if props.flags & (DRM_MODE_PROP_ENUM | DRM_MODE_PROP_BITMASK) != 0 {
        for (_, v) in props.enums {
            vals.push(*v);
        }
    } else {
        vals.extend_from_slice(props.values);
    }

    if !vals.is_empty() && values_ptr != 0 {
        if !crate::arch::uaccess::access_ok(values_ptr, vals.len() * 8) {
            return -14;
        }
        for (i, v) in vals.iter().enumerate() {
            if !crate::arch::uaccess_safe::write_user(values_ptr + i * 8, *v) {
                return -14;
            }
        }
    }
    if !props.enums.is_empty() && enums_ptr != 0 {
        if !crate::arch::uaccess::access_ok(enums_ptr, props.enums.len() * 40) {
            return -14;
        }
        for (i, (ename, ev)) in props.enums.iter().enumerate() {
            let mut rec = [0u8; 40];
            rec[..8].copy_from_slice(&ev.to_ne_bytes());
            let en = ename.len().min(31);
            rec[8..8 + en].copy_from_slice(&ename.as_bytes()[..en]);
            if crate::arch::uaccess_safe::copy_out(enums_ptr + i * 40, &rec) != 0 {
                return -14;
            }
        }
    }

    b[24..56].copy_from_slice(&name);
    wru32(&mut b, 56, vals.len() as u32);
    wru32(&mut b, 60, props.enums.len() as u32);
    wru32(&mut b, 20, props.flags);
    if !copy_out(arg, &b, N) {
        return -14;
    }
    0
}

/// Find a property descriptor by its id (search all three lists).
fn props_for_obj_by_prop(prop_id: u32) -> Option<PropDesc> {
    if let Some(p) = crtc_props().iter().find(|p| p.prop_id == prop_id) {
        return Some(clone_prop(p));
    }
    if let Some(p) = connector_props().iter().find(|p| p.prop_id == prop_id) {
        return Some(clone_prop(p));
    }
    if let Some(p) = plane_props().iter().find(|p| p.prop_id == prop_id) {
        return Some(clone_prop(p));
    }
    if plane_name_prop().prop_id == prop_id {
        return Some(plane_name_prop());
    }
    None
}

/// PropDesc carries &'static data — cheap to clone out of the arrays.
fn clone_prop(p: &PropDesc) -> PropDesc {
    PropDesc {
        prop_id: p.prop_id,
        name: p.name,
        flags: p.flags,
        enums: p.enums,
        value: p.value,
        values: p.values,
    }
}

// --- blobs ------------------------------------------------------------

fn create_prop_blob(arg: usize) -> i64 {
    let Some(b) = copy_in::<16>(arg, 16) else { return -14 };
    let data = rdu64(&b, 0) as usize;
    let len = rdu32(&b, 8) as usize;
    if len > 4096 {
        return -22;
    }
    let mut buf = vec![0u8; len];
    if len > 0 {
        if !crate::arch::uaccess::access_ok(data, len) {
            return -14;
        }
        // SAFETY: data validated; buf is len bytes.
        if crate::arch::uaccess_safe::copy_in(&mut buf[..len], data) != 0 {
            return -14;
        }
    }
    let id = NEXT_BLOB_ID.fetch_add(1, Ordering::Relaxed);
    let mut st = DRM_STATE.lock_irqsave();
    st.blobs.insert(id, buf);
    drop(st);

    let mut out = [0u8; 16];
    wru32(&mut out, 12, id);
    if !copy_out(arg, &out, 16) {
        return -14;
    }
    0
}

fn destroy_prop_blob(blob_id: u32) -> i64 {
    let mut st = DRM_STATE.lock_irqsave();
    match st.blobs.remove(&blob_id) {
        Some(_) => 0,
        None => -22,
    }
}

fn get_prop_blob(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<16>(arg, 16) else { return -14 };
    let blob_id = rdu32(&b, 0);
    let data_ptr = rdu64(&b, 8) as usize;

    let len = {
        let st = DRM_STATE.lock_irqsave();
        match st.blobs.get(&blob_id) {
            Some(v) => v.len(),
            None => return -22,
        }
    };
    if data_ptr != 0 {
        let st = DRM_STATE.lock_irqsave();
        if let Some(v) = st.blobs.get(&blob_id) {
            if !crate::arch::uaccess::access_ok(data_ptr, v.len()) {
                drop(st);
                return -14;
            }
            let ret = crate::arch::uaccess_safe::copy_out(data_ptr, v.as_slice());
            drop(st);
            if ret != 0 {
                return -14;
            }
        }
    }
    wru32(&mut b, 4, len as u32);
    if !copy_out(arg, &b, 16) {
        return -14;
    }
    0
}

// --- GEM / dumb buffers ------------------------------------------------------------

/// Allocate a GEM object of `size` bytes: a page-aligned kernel-heap
/// block (linear-mapped, so `phys` is what virtio ATTACH_BACKING and the
/// user mapping both address) entered in the handle table. The table
/// holds one reference; the caller gets another.
pub fn gem_create(size: usize) -> Result<Arc<GemObject>, i64> {
    let layout = match Layout::from_size_align(size, 4096) {
        Ok(l) => l,
        Err(_) => return Err(-22), // EINVAL
    };
    // Layout has non-zero size; null-checked below (INV-DRV-ALLOC).
    let kva = crate::drivers::edges::raw_alloc_zeroed(layout);
    if kva.is_null() {
        return Err(-12); // ENOMEM
    }
    let phys = crate::arch::mm::virt_to_phys(crate::arch::mm::VirtAddr::new(kva as u64)).0;
    let id = NEXT_GEM_ID.fetch_add(1, Ordering::Relaxed);
    let gem = Arc::new(GemObject {
        id,
        kva,
        phys,
        size,
        layout,
        virtio_res: AtomicU32::new(0),
        vma_refs: AtomicU32::new(0),
        handle_closed: AtomicBool::new(false),
        idle_since: AtomicU64::new(0),
    });
    let mut st = DRM_STATE.lock_irqsave();
    st.gems.insert(id, gem.clone());
    drop(st);
    Ok(gem)
}

fn create_dumb(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<32>(arg, 32) else { return -14 };
    let height = rdu32(&b, 0);
    let width = rdu32(&b, 4);
    let bpp = rdu32(&b, 8);
    if width == 0 || height == 0 || (bpp != 32 && bpp != 16 && bpp != 24) {
        return -22;
    }
    let pitch = width * (bpp / 8);
    let size = (pitch as u64 * height as u64) as usize;
    let gem = match gem_create(size) {
        Ok(g) => g,
        Err(e) => return e,
    };

    wru32(&mut b, 16, gem.id); // handle
    wru32(&mut b, 20, pitch);
    wru64(&mut b, 24, size as u64);
    if !copy_out(arg, &b, 32) {
        return -14;
    }
    0
}

pub(crate) fn gem_close(handle: u32) -> i64 {
    if handle == 0 {
        return -22;
    }
    // Reference drm_gem_handle_create gives each open file its own
    // handle namespace: an exporter's GEM_CLOSE only removes ITS file's
    // handle and the object lives while any other file's handle (or the
    // prime import) keeps a reference. This kernel's table is global, so
    // the faithful proxy is reference-count-shaped: the entry stays while
    // another holder still has a clone (RS's cached EGLImage resolves
    // through this entry) — removing it unconditionally left the
    // compositor's next MAP_DUMB of handle 1003 with a dead key and
    // Mesa's llvmpipe assert-aborted render_service on every first
    // composition (oh-svc lane, boot oh-glm5).
    //
    // Mappings count as holders too (INV-VMA-5): the backing is kernel
    // heap shown to user space by physical address, and a close that
    // freed it while another process still had the buffer mapped handed
    // that process write access to whatever the allocator reused the
    // block for (the wild-write family: ASCII bytes in pointer-bearing
    // statics and Task structs, once the display stack ran).
    //
    // The release itself is never done HERE. With no mapping left the
    // entry only becomes a retire candidate: VMA surgery on another
    // thread (mprotect split, a partial munmap) takes a record out and
    // puts its pieces back, so "zero mappings" read at close time can be
    // a transient. gem_retire_pending releases the entry once no mapping
    // has shown it for the grace interval AND no other holder is left.
    {
        let mut st = DRM_STATE.lock_irqsave();
        let Some(gem) = st.gems.get(&handle) else {
            return -22;
        };
        gem.handle_closed.store(true, Ordering::Release);
        if gem.vma_refs.load(Ordering::Acquire) == 0 {
            gem.idle_since
                .store(crate::drivers::timer::get_jiffies(), Ordering::Release);
        }
        st.retire_pending.insert(handle);
        RETIRE_HAS_PENDING.store(true, Ordering::Relaxed);
    }
    // The caller's handle close SUCCEEDED — the object merely stays for
    // its mappings and other holders. The reference's per-file handle
    // tables make a close never fail because another file shares the
    // OBJECT; reporting -EINVAL here made Mesa's GEM_CLOSE on shared
    // buffers look failed (errno-shape divergence; the shared-keep
    // behavior itself is the oh-glm5 fix above).
    0
}

/// Table view of GEM `id`, for the tests and for diagnostics: its mapping
/// references, whether the handle was closed, and how many owners hold
/// the object (the table's reference included). `None` once released.
pub fn gem_debug_state(id: u32) -> Option<(u32, bool, usize)> {
    let st = DRM_STATE.lock_irqsave();
    st.gems.get(&id).map(|gem| {
        (
            gem.vma_refs.load(Ordering::Acquire),
            gem.handle_closed.load(Ordering::Acquire),
            Arc::strong_count(gem),
        )
    })
}

fn map_dumb(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<16>(arg, 16) else { return -14 };
    let handle = rdu32(&b, 0);
    let exists = DRM_STATE.lock_irqsave().gems.contains_key(&handle);
    if !exists {
        return -22;
    }
    // Fake offset: the mmap path on the DRM fd decodes the GEM id from
    // the low bits of the file offset.
    wru64(&mut b, 8, (handle as u64) << 12);
    if !copy_out(arg, &b, 16) {
        return -14;
    }
    0
}

// --- prime import/export ------------------------------------------------------------

/// PRIME_HANDLE_TO_FD: install an anonymous dma-buf-style file that
/// carries the GEM object (mmap + DMA_BUF_IOCTL_SYNC + FD_TO_HANDLE).
fn prime_handle_to_fd(arg: usize, size: usize) -> i64 {
    // Copy exactly the userspace struct size (12 upstream, 16 for the
    // old baked constant): a fixed 16 would read/write 4 bytes past a
    // 12-byte caller struct (stack corruption — same class as the
    // modeinfo 72/68 bug).
    let Some(mut b) = copy_in::<16>(arg, size) else { return -14 };
    let handle = rdu32(&b, 0);
    let flags = rdu32(&b, 4);
    let gem = {
        let st = DRM_STATE.lock_irqsave();
        st.gems.get(&handle).cloned()
    };
    let Some(gem) = gem else { return -22 };

    let fdt = match crate::sched::get_current_fdtable() {
        Some(t) => t,
        None => return -9,
    };
    let Some(fd) = fdt.alloc_fd() else { return -24 }; // EMFILE
    let mut file_flags = crate::fs::file::FileFlags::O_RDWR;
    if flags & 0x80000 != 0 {
        // DRM_CLOEXEC
        file_flags |= crate::fs::file::FileFlags::O_CLOEXEC;
    }
    let file = Arc::new(crate::fs::file::File::new(crate::fs::file::FileFlags::new(
        file_flags,
    )));
    file.set_ops(&PRIME_OPS);
    // SAFETY: private_data is a Box<Arc<GemObject>>; prime_close frees it.
    file.set_private_data(alloc::boxed::Box::into_raw(alloc::boxed::Box::new(gem)) as *mut u8);
    if fdt.install_fd(fd, file).is_err() {
        return -24;
    }
    if flags & 0x80000 != 0 {
        fdt.set_fd_cloexec(fd, true);
    }

    wru32(&mut b, 8, fd as u32);
    if !copy_out(arg, &b, size) {
        // Best effort: the fd is installed; userspace will just fail.
        return 0;
    }
    0
}

/// PRIME_FD_TO_HANDLE: resolve a prime fd back to a GEM handle. The fd
/// may have been exported on the other node (or another process).
fn prime_fd_to_handle(arg: usize, size: usize) -> i64 {
    // See prime_handle_to_fd: copy exactly the caller's struct size.
    let Some(mut b) = copy_in::<16>(arg, size) else { return -14 };
    let prime_fd = rdu32(&b, 8) as i32;
    if prime_fd < 0 {
        return -22;
    }
    let Some(file) = (crate::fs::file::get_file_fd(prime_fd as usize)) else {
        static DEAD_N: AtomicU32 = AtomicU32::new(0);
        let n = DEAD_N.fetch_add(1, Ordering::Relaxed);
        if n < 20 {
            crate::pr_warn!(
                "drm: prime import fd={} DEAD (EBADF) pid={}",
                prime_fd,
                crate::process::current_pid()
            );
        }
        return -9; // EBADF
    };
    if !is_prime_file(&file) {
        static NOTPRIME_N: AtomicU32 = AtomicU32::new(0);
        let n = NOTPRIME_N.fetch_add(1, Ordering::Relaxed);
        if n < 20 {
            crate::pr_warn!(
                "drm: prime import fd={} NOT a dma-buf (EINVAL) pid={}",
                prime_fd,
                crate::process::current_pid()
            );
        }
        return -22; // EINVAL: not a dma-buf
    }
    let Some(gem) = prime_file_gem(&file) else { return -22 };

    // Compose-content probe: layer-texture imports carry the CLIENT's
    // finished frame (the producer drew before queueing) — non-zero
    // content here means the client rendered; zero means its rendering
    // never reached the buffer. Hunt tap (known-gap 4): the probe walks
    // the WHOLE buffer (up to 3.7MB of volatile reads per import) —
    // gated behind rux:ohhunt (retired dfx=ohhunt) so standard boots pay nothing.
    static IMPORT_TRACE_N: AtomicU32 = AtomicU32::new(0);
    if crate::trace::EVENT_OHHUNT.armed() {
        let it = IMPORT_TRACE_N.fetch_add(1, Ordering::Relaxed);
        if it < 24 || it % 20 == 0 {
            let mut nz: usize = 0;
            let mut clear: usize = 0;
            let mut samples = [0u32; 3];
            // SAFETY: gem.kva..gem.kva+size is the object's backing; every
            // sample offset below is clamped into that range (the fixed
            // 720p/3072-pitch sample geometry only fits full-size frame GEMs —
            // an imported smaller buffer made the unclamped reads walk past the
            // allocation).
            {
                let base = gem.kva as *const u32;
                let words = gem.size / 4;
                for i in 0..words {
                    let v = crate::drivers::edges::volatile_read_u32_at(base, i);
                    if v != 0 {
                        nz += 1;
                        if v == 0xff00_0000 {
                            clear += 1;
                        }
                    }
                }
                let row_words = 983040 / 1280; // pitch/4 for these buffers
                let s = |off: usize| -> u32 {
                    if off < words {
                        crate::drivers::edges::volatile_read_u32_at(base, off)
                    } else {
                        0
                    }
                };
                samples[0] = s(row_words * 640 + 360);
                samples[1] = s(row_words * 640 + 200);
                samples[2] = s(row_words * 300 + 360);
            }
            crate::pr_warn!(
                "drm: import#{} pid={} fd={} gem={} nz={} clear={} s0={:08x} s1={:08x} s2={:08x}",
                it,
                crate::process::current_pid(),
                prime_fd,
                gem.id,
                nz,
                clear,
                samples[0],
                samples[1],
                samples[2]
            );
        }
    }

    // Re-register under the gem's id if the handle side was already
    // GEM_CLOSEd (cross-process import): the object stays alive through
    // the prime fd's Arc.
    let handle = gem.id;
    {
        let mut st = DRM_STATE.lock_irqsave();
        if !st.gems.contains_key(&handle) {
            st.gems.insert(handle, gem);
        }
    }
    wru32(&mut b, 0, handle);
    if !copy_out(arg, &b, size) {
        return -14;
    }
    0
}

/// Ioctls on a prime fd (dma-buf file).
pub fn prime_file_ioctl(_file: &crate::fs::file::File, request: u32, _arg: usize) -> Option<i64> {
    match request {
        DMA_BUF_IOCTL_SYNC => Some(0), // cache coherent: nothing to do
        _ => Some(-25),                // ENOTTY
    }
}

// --- framebuffers ------------------------------------------------------------

fn addfb(arg: usize) -> i64 {
    // struct drm_mode_fb_cmd is 28 bytes: fb_id(0) width(4) height(8)
    // pitch(12) bpp(16) depth(20) handle(24). The old code copied 24
    // bytes and read handle at offset 24 — an out-of-bounds slice index
    // that would panic the kernel; the wrong ioctl size (24 vs 28) also
    // made the request number mismatch libdrm's, so ADDFB answered
    // ENOTTY instead.
    let Some(b) = copy_in::<28>(arg, 28) else { return -14 };
    let width = rdu32(&b, 4);
    let height = rdu32(&b, 8);
    let pitch = rdu32(&b, 12);
    let bpp = rdu32(&b, 16);
    let handle = rdu32(&b, 24);
    let fourcc = match bpp {
        32 => 0x3432_5241, // ARGB8888
        _ => return -22,
    };
    add_fb_common(arg, 28, handle, width, height, pitch, fourcc)
}

fn addfb2(arg: usize) -> i64 {
    let Some(b) = copy_in::<104>(arg, 104) else { return -14 };
    let width = rdu32(&b, 4);
    let height = rdu32(&b, 8);
    let fourcc = rdu32(&b, 12);
    let handle = rdu32(&b, 20); // handles[0]
    let pitch = rdu32(&b, 36); // pitches[0]
    let offset = rdu32(&b, 52); // offsets[0]
    if offset != 0 {
        return -22; // single-plane only
    }
    add_fb_common(arg, 104, handle, width, height, pitch, fourcc)
}

fn add_fb_common(arg: usize, size: usize, handle: u32, width: u32, height: u32, pitch: u32, fourcc: u32) -> i64 {
    if width == 0 || height == 0 || pitch == 0 {
        return -22;
    }
    let Some(vfmt) = virtio_format_for(fourcc) else {
        return -22; // unsupported pixel format
    };
    let gem = {
        let st = DRM_STATE.lock_irqsave();
        st.gems.get(&handle).cloned()
    };
    let Some(gem) = gem else { return -22 };
    // The GEM buffer must actually cover the framebuffer.
    if pitch as u64 * height as u64 > gem.size as u64 {
        return -22;
    }

    let fb_id = NEXT_FB_ID.fetch_add(1, Ordering::Relaxed);
    let mut st = DRM_STATE.lock_irqsave();
    st.fbs.insert(
        fb_id,
        FbObject {
            _gem: gem,
            width,
            height,
            pitch,
            virtio_format: vfmt,
            hot_x: 0,
            hot_y: 0,
        },
    );
    drop(st);

    // Bring-up trace: every FB creation (the composer makes one per
    // present; the handle/pitch pair identifies which GEM backs it).
    // 110th: rides the ohhunt gate (~60 lines per perf boot).
    static FB_TRACE_N: AtomicU32 = AtomicU32::new(0);
    let fn_ = FB_TRACE_N.fetch_add(1, Ordering::Relaxed);

    let mut out = [0u8; 104];
    wru32(&mut out, 0, fb_id);
    if !copy_out(arg, &out, size) {
        return -14;
    }
    0
}

fn rmfb(fb_id: u32) -> i64 {
    let mut st = DRM_STATE.lock_irqsave();
    match st.fbs.remove(&fb_id) {
        Some(_) => 0,
        None => -22,
    }
}

// --- page flip ------------------------------------------------------------

/// A rectangle of a framebuffer, in framebuffer pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

const fn damage(x: u32, y: u32, width: u32, height: u32) -> DamageRect {
    DamageRect { x, y, width, height }
}

impl DamageRect {
    /// The part that lies inside `clip`, or None when none of it does.
    pub(crate) fn clip_to(&self, clip: DamageRect) -> Option<DamageRect> {
        let x1 = self.x.max(clip.x);
        let y1 = self.y.max(clip.y);
        let x2 = (self.x + self.width).min(clip.x + clip.width);
        let y2 = (self.y + self.height).min(clip.y + clip.height);
        if x2 <= x1 || y2 <= y1 {
            return None;
        }
        Some(DamageRect { x: x1, y: y1, width: x2 - x1, height: y2 - y1 })
    }

    /// The smallest rectangle holding both.
    pub(crate) fn merge(self, other: DamageRect) -> DamageRect {
        let x1 = self.x.min(other.x);
        let y1 = self.y.min(other.y);
        let x2 = (self.x + self.width).max(other.x + other.width);
        let y2 = (self.y + self.height).max(other.y + other.height);
        DamageRect { x: x1, y: y1, width: x2 - x1, height: y2 - y1 }
    }
}

/// What a framebuffer shows: one GEM object, and how its pixels lie in it.
struct ScanoutFb {
    gem: Arc<GemObject>,
    width: u32,
    height: u32,
    pitch: u32,
    virtio_format: u32,
    /// The pointer's hotspot inside the image (cursor plane only).
    hot_x: u32,
    hot_y: u32,
}

impl ScanoutFb {
    /// The whole framebuffer.
    fn full(&self) -> DamageRect {
        damage(0, 0, self.width, self.height)
    }

    /// The GEM's width in pixels, which is the resource's. Gralloc
    /// allocates FB buffers width-aligned to 64 pixels (720 content on a
    /// 768-pixel row, pitch 3072), so a resource built at the FB's 720
    /// width makes QEMU read guest rows 2880 bytes apart — every row
    /// drifts 192 bytes and the scanout shows a diagonally sheared frame.
    /// The resource takes the memory's true geometry and the scanout
    /// shows the FB's subrectangle.
    fn resource_width(&self) -> u32 {
        if self.pitch >= self.width * 4 && self.pitch % 4 == 0 && self.pitch / 4 >= self.width {
            self.pitch / 4
        } else {
            self.width
        }
    }
}

/// Framebuffer `fb_id`, or -ENOENT when there is none.
fn fb_to_show(fb_id: u32) -> Result<ScanoutFb, i64> {
    let st = DRM_STATE.lock_irqsave();
    match st.fbs.get(&fb_id) {
        Some(fb) => Ok(ScanoutFb {
            gem: fb._gem.clone(),
            width: fb.width,
            height: fb.height,
            pitch: fb.pitch,
            virtio_format: fb.virtio_format,
            hot_x: fb.hot_x,
            hot_y: fb.hot_y,
        }),
        None => Err(-2), // ENOENT
    }
}

/// The host-side 2D resource of a GEM object, created on first use and
/// attached to the object's memory: `width` pixels of the object's
/// stride and `height` rows, in `virtio_format`. None when the device
/// refused.
fn gem_resource(
    gpu: &crate::drivers::gpu::VirtioGpuDevice,
    gem: &Arc<GemObject>,
    width: u32,
    height: u32,
    virtio_format: u32,
) -> Option<u32> {
    let mut res = gem.virtio_res.load(Ordering::Acquire);
    if res == 0 {
        let id = NEXT_VIRTIO_RES.fetch_add(1, Ordering::Relaxed);
        gpu.create_resource_2d_id(id, width, height, virtio_format)?;
        gpu.attach_backing_id(id, gem.phys, gem.size as u32)?;
        gem.virtio_res.store(id, Ordering::Release);
        res = id;
    }
    Some(res)
}

/// Point scanout 0 at resource `res`, showing framebuffer `fb_id`, unless
/// it already does and no modeset asks for it again. The state lock is
/// taken only around the reads and the record: the device transaction in
/// between can take milliseconds.
fn bind_scanout(
    gpu: &crate::drivers::gpu::VirtioGpuDevice,
    res: u32,
    fb_id: u32,
    fb: &ScanoutFb,
    modeset: bool,
) -> bool {
    if !modeset {
        let st = DRM_STATE.lock_irqsave();
        if st.scanout_res == res && st.scanout_fb == fb_id {
            return true;
        }
    }
    // The scanout rectangle is the framebuffer's part of the resource.
    if !gpu.set_scanout_rect(0, res, fb.width, fb.height, fb.resource_width()) {
        return false;
    }
    let mut st = DRM_STATE.lock_irqsave();
    st.scanout_res = res;
    st.scanout_fb = fb_id;
    true
}

/// Bring `damage` of framebuffer `fb_id` from guest memory to the host
/// and present it on scanout 0 — the reference's
/// virtio_gpu_primary_plane_update for a dumb buffer: TRANSFER_TO_HOST_2D
/// copies the rectangle, SET_SCANOUT binds the resource when the
/// framebuffer on the plane changes or a modeset asks for it, and
/// RESOURCE_FLUSH presents the rectangle. Every step waits for the
/// device, which is what makes a DIRTYFB call the rate limit the
/// reference documents for it.
fn present_rect(fb_id: u32, fb: &ScanoutFb, damage: DamageRect, modeset: bool) -> i64 {
    let res_w = fb.resource_width();
    let ok = crate::drivers::gpu::with_gpu_device(|gpu| {
        // First showing of this buffer: create its host-side resource.
        let res = match gem_resource(gpu, &fb.gem, res_w, fb.height, fb.virtio_format) {
            Some(res) => res,
            None => return false,
        };
        // Guest RAM -> host resource storage. The first row of the
        // rectangle is at the offset; the next ones lie a resource stride
        // (res_w * 4, the GEM pitch) apart, as the device reads them.
        let offset = damage.x as u64 * 4 + damage.y as u64 * fb.pitch as u64;
        if !gpu.transfer_to_host_2d_rect(
            res,
            offset,
            damage.x,
            damage.y,
            damage.width,
            damage.height,
        ) {
            return false;
        }
        if !bind_scanout(gpu, res, fb_id, fb, modeset) {
            return false;
        }
        gpu.resource_flush_rect(res, damage.x, damage.y, damage.width, damage.height)
            == Some(true)
    });
    match ok {
        Some(true) => 0,
        Some(false) => -5,   // EIO
        None => -19,         // ENODEV: no virtio-gpu device
    }
}

/// Show all of framebuffer `fb_id` on scanout 0 (a page flip or an atomic
/// commit): the framebuffer is brought to the host whole and bound when
/// it is not the one on the plane.
fn present_fb(fb_id: u32) -> i64 {
    let fb = match fb_to_show(fb_id) {
        Ok(fb) => fb,
        Err(e) => return e,
    };
    let ret = present_rect(fb_id, &fb, fb.full(), false);
    if ret == 0 {
        static FIRST_FLIP: AtomicU32 = AtomicU32::new(0);
        if FIRST_FLIP.fetch_add(1, Ordering::Relaxed) == 0 {
            crate::pr_warn!(
                "drm: first page flip on screen (fb {} {}x{})",
                fb_id,
                fb.width,
                fb.height
            );
        }
    } else {
        crate::pr_warn!(
            "drm: showing fb {} failed ({})",
            fb_id,
            ret
        );
    }
    ret
}

// --- cursor plane ------------------------------------------------------------

/// DRM_IOCTL_MODE_CURSOR / MODE_CURSOR2: the pointer on the CRTC through
/// the legacy calls. As in the reference (drm_mode_cursor_universal) the
/// call becomes an update of the CRTC's cursor plane: the buffer handle
/// becomes a framebuffer of `width` x `height` ARGB8888 pixels (handle 0
/// hides the pointer), a call without a position keeps the last one, and
/// the shown image stays for a call that only moves.
fn mode_cursor(arg: usize, size: usize) -> i64 {
    let Some(b) = copy_in::<36>(arg, size) else { return -14 };
    let flags = rdu32(&b, 0);
    let crtc_id = rdu32(&b, 4);
    let req_x = rdu32(&b, 8) as i32;
    let req_y = rdu32(&b, 12) as i32;
    let width = rdu32(&b, 16);
    let height = rdu32(&b, 20);
    let (handle, hot_x, hot_y) = if size == 36 {
        (rdu32(&b, 24), rdu32(&b, 28) as i32, rdu32(&b, 32) as i32)
    } else {
        (rdu32(&b, 24), 0, 0)
    };
    if flags == 0 || flags & !DRM_MODE_CURSOR_FLAGS != 0 {
        return -22; // EINVAL
    }
    if crtc_id != OBJ_CRTC {
        return -2; // ENOENT: no such CRTC
    }

    let shown = DRM_STATE.lock_irqsave().cursor;
    let fb = if flags & DRM_MODE_CURSOR_BO != 0 {
        if handle == 0 {
            0
        } else {
            // The hotspot is signed on the wire; the device takes the same word.
            match cursor_framebuffer(handle, width, height, hot_x as u32, hot_y as u32) {
                Ok(fb) => fb,
                Err(e) => return e,
            }
        }
    } else {
        shown.fb
    };
    let moves = flags & DRM_MODE_CURSOR_MOVE != 0;
    let x = if moves { req_x } else { shown.x };
    let y = if moves { req_y } else { shown.y };

    let ret = show_cursor(&shown, fb, x, y);
    let mut st = DRM_STATE.lock_irqsave();
    if ret == 0 {
        st.cursor.fb = fb;
        if moves {
            st.cursor.x = x;
            st.cursor.y = y;
        }
    }
    // A framebuffer that is not the one on the plane has no other user:
    // the image the plane stopped showing, or one that could not be shown
    // (the reference's drm_framebuffer_put of both).
    for unused in [shown.fb, fb] {
        if unused != 0 && unused != st.cursor.fb {
            st.fbs.remove(&unused);
        }
    }
    ret
}

/// The cursor plane's framebuffer for GEM `handle` (the reference's
/// drm_internal_framebuffer_create for the cursor call): `width` x
/// `height` ARGB8888 pixels on the object's rows, tightly packed.
fn cursor_framebuffer(handle: u32, width: u32, height: u32, hot_x: u32, hot_y: u32) -> Result<u32, i64> {
    let pitch = match width.checked_mul(4) {
        Some(p) if height != 0 => p,
        _ => return Err(-22), // EINVAL
    };
    let gem = {
        let st = DRM_STATE.lock_irqsave();
        st.gems.get(&handle).cloned()
    };
    // No such GEM handle in the caller's table.
    let Some(gem) = gem else { return Err(-2) };
    if pitch as u64 * height as u64 > gem.size as u64 {
        return Err(-22);
    }
    let Some(vfmt) = virtio_format_for(0x3432_5241) else { return Err(-22) }; // ARGB8888

    let fb_id = NEXT_FB_ID.fetch_add(1, Ordering::Relaxed);
    DRM_STATE.lock_irqsave().fbs.insert(
        fb_id,
        FbObject {
            _gem: gem,
            width,
            height,
            pitch,
            virtio_format: vfmt,
            hot_x,
            hot_y,
        },
    );
    Ok(fb_id)
}

/// Put the cursor plane on the scanout (the reference's
/// virtio_gpu_cursor_plane_update). A new image is brought to the host
/// whole and named by UPDATE_CURSOR, with its hotspot; an image already
/// named only moves (MOVE_CURSOR).
fn show_cursor(shown: &CursorPlane, fb: u32, x: i32, y: i32) -> i64 {
    let new = if fb != 0 {
        match fb_to_show(fb) {
            Ok(f) => Some(f),
            Err(e) => return e,
        }
    } else {
        None
    };
    let ok = crate::drivers::gpu::with_gpu_device(|gpu| {
        let mut resource = 0;
        let (mut hot_x, mut hot_y) = (0, 0);
        if let Some(f) = &new {
            if fb != shown.fb {
                let res = match gem_resource(gpu, &f.gem, f.resource_width(), f.height, f.virtio_format) {
                    Some(res) => res,
                    None => return false,
                };
                if !gpu.transfer_to_host_2d_rect(res, 0, 0, 0, f.width, f.height) {
                    return false;
                }
            }
            resource = f.gem.virtio_res.load(Ordering::Acquire);
            hot_x = f.hot_x;
            hot_y = f.hot_y;
        }
        gpu.set_cursor(
            if resource != 0 { Some(resource) } else { None },
            fb == shown.fb,
            x,
            y,
            hot_x,
            hot_y,
        )
    });
    match ok {
        Some(true) => 0,
        Some(false) => -5, // EIO
        None => -19,       // ENODEV: no virtio-gpu device
    }
}

fn page_flip(arg: usize) -> i64 {
    let Some(b) = copy_in::<24>(arg, 24) else { return -14 };
    let fb_id = rdu32(&b, 4);
    if rdu32(&b, 0) != OBJ_CRTC {
        return -22;
    }
    present_fb(fb_id)
}

/// _DRM_MODE_FB_DIRTY_ANNOTATE_COPY: the clips come in (source,
/// destination) pairs, so their count is even.
const DRM_MODE_FB_DIRTY_ANNOTATE_COPY: u32 = 0x01;
/// DRM_MODE_FB_DIRTY_FLAGS: the flags the ioctl defines.
const DRM_MODE_FB_DIRTY_FLAGS: u32 = 0x03;
/// DRM_MODE_FB_DIRTY_MAX_CLIPS.
const DRM_MODE_FB_DIRTY_MAX_CLIPS: i32 = 256;

/// DIRTYFB (drm_mode_dirtyfb_ioctl, then the reference's
/// drm_atomic_helper_dirtyfb and plane update): the caller has written
/// the rectangles into the framebuffer's storage and asks for them to be
/// shown. Every plane showing the framebuffer is updated, on the union of
/// its rectangles cut to the plane's rectangle; no rectangles means the
/// whole plane. Until 2026-12-09 this answered ENOTTY, so the X server's
/// ShadowFB updates (a copy into the mapped dumb buffer, then this call;
/// it never flips) never reached the host.
fn dirty_fb(arg: usize) -> i64 {
    let Some(b) = copy_in::<24>(arg, 24) else { return -14 };
    let fb_id = rdu32(&b, 0);
    let flags = rdu32(&b, 4) & DRM_MODE_FB_DIRTY_FLAGS;
    let num_clips = rdu32(&b, 12) as i32;
    let clips_ptr = rdu64(&b, 16) as usize;

    let showing = {
        let st = DRM_STATE.lock_irqsave();
        if !st.fbs.contains_key(&fb_id) {
            return -2; // ENOENT
        }
        st.scanout_fb == fb_id
    };
    if (num_clips == 0) != (clips_ptr == 0) {
        return -22; // EINVAL
    }
    if flags & DRM_MODE_FB_DIRTY_ANNOTATE_COPY != 0 && num_clips % 2 != 0 {
        return -22; // EINVAL: annotated copies come in pairs
    }
    if !(0..=DRM_MODE_FB_DIRTY_MAX_CLIPS).contains(&num_clips) {
        return -22; // EINVAL
    }
    if !showing {
        // No plane shows this framebuffer: nothing to do, and no error.
        return 0;
    }
    let Ok(fb) = fb_to_show(fb_id) else {
        return -2;
    };
    if num_clips == 0 {
        // No rectangles: the whole plane (drm_atomic_helper_dirtyfb —
        // "if num_clips is 0 then this helper will do a full plane
        // update"). Until 2026-12-09 this answered 0 and did nothing, and
        // a frame the X server reported as a whole was not shown: a
        // window that had just been mapped stayed invisible until a
        // later, smaller update covered it.
        return present_rect(fb_id, &fb, fb.full(), false);
    }
    // struct drm_clip_rect: x1, y1, x2, y2 (unsigned short).
    let mut clips: alloc::vec::Vec<(u16, u16, u16, u16)> = alloc::vec::Vec::new();
    for i in 0..num_clips as usize {
        let Some(c) = copy_in::<8>(clips_ptr + i * 8, 8) else {
            return -14;
        };
        clips.push((
            u16::from_ne_bytes(c[0..2].try_into().unwrap()),
            u16::from_ne_bytes(c[2..4].try_into().unwrap()),
            u16::from_ne_bytes(c[4..6].try_into().unwrap()),
            u16::from_ne_bytes(c[6..8].try_into().unwrap()),
        ));
    }
    let annotate_copy = flags & DRM_MODE_FB_DIRTY_ANNOTATE_COPY != 0;
    match dirty_union(&clips, annotate_copy, fb.full()) {
        Some(merged) => present_rect(fb_id, &fb, merged, false),
        // Nothing of the clips lies on the framebuffer.
        None => 0,
    }
}

/// The union of the dirty rectangles of a DIRTYFB call, each cut to the
/// framebuffer. An annotated copy names (source, destination) pairs and
/// only the destinations are dirty (the reference's
/// convert_clip_rect_to_rect steps over the sources); `None` is an empty
/// union. No rectangles at all is not an empty union but the whole
/// framebuffer, which the caller answers without coming here.
pub(crate) fn dirty_union(
    clips: &[(u16, u16, u16, u16)],
    annotate_copy: bool,
    bounds: DamageRect,
) -> Option<DamageRect> {
    let step = if annotate_copy { 2 } else { 1 };
    let mut merged: Option<DamageRect> = None;
    for &(x1, y1, x2, y2) in clips.iter().step_by(step) {
        let clip = damage(
            x1.min(x2) as u32,
            y1.min(y2) as u32,
            x2.saturating_sub(x1) as u32,
            y2.saturating_sub(y1) as u32,
        );
        if let Some(part) = clip.clip_to(bounds) {
            merged = Some(match merged {
                None => part,
                Some(m) => m.merge(part),
            });
        }
    }
    merged
}

/// MODE_ATOMIC: walk the OH-layout request arrays, pick up the primary
/// plane's FB_ID (and CRTC attach), then present.
fn mode_atomic(arg: usize) -> i64 {
    const MAX_OBJS: usize = 8;
    const MAX_PROPS: usize = 96;
    let Some(b) = copy_in::<56>(arg, 56) else { return -14 };
    let flags = rdu32(&b, 0);
    let count_objs = rdu32(&b, 4) as usize;
    let objs_ptr = rdu64(&b, 8) as usize;
    let counts_ptr = rdu64(&b, 16) as usize;
    let props_ptr = rdu64(&b, 24) as usize;
    let values_ptr = rdu64(&b, 32) as usize;

    const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x0100;

    if count_objs > MAX_OBJS {
        return -7; // E2BIG
    }
    if count_objs == 0 {
        return -22;
    }
    if !crate::arch::uaccess::access_ok(objs_ptr, count_objs * 4)
        || !crate::arch::uaccess::access_ok(counts_ptr, count_objs * 4)
    {
        return -14;
    }
    let mut objs = [0u32; MAX_OBJS];
    let mut counts = [0u32; MAX_OBJS];
    let mut total = 0usize;
    // Pointers validated above; the safe scalar reader.
    for i in 0..count_objs {
        let Some(o) = crate::arch::uaccess_safe::read_user::<u32>(objs_ptr + i * 4) else {
            return -14;
        };
        let Some(c) = crate::arch::uaccess_safe::read_user::<u32>(counts_ptr + i * 4) else {
            return -14;
        };
        objs[i] = o;
        counts[i] = c;
        total += c as usize;
    }
    if total > MAX_PROPS {
        return -7;
    }
    if total > 0
        && (!crate::arch::uaccess::access_ok(props_ptr, total * 4)
            || !crate::arch::uaccess::access_ok(values_ptr, total * 8))
    {
        return -14;
    }
    let mut props = [0u32; MAX_PROPS];
    let mut values = [0u64; MAX_PROPS];
    // Pointers validated above; the safe scalar reader.
    for i in 0..total {
        let Some(p) = crate::arch::uaccess_safe::read_user::<u32>(props_ptr + i * 4) else {
            return -14;
        };
        props[i] = p;
        let Some(v) = crate::arch::uaccess_safe::read_user::<u64>(values_ptr + i * 8) else {
            return -14;
        };
        values[i] = v;
    }

    // Walk the flattened arrays tracking the object each property
    // belongs to.
    let mut flip_fb: u32 = 0;
    let mut idx = 0usize;
    // Bring-up trace (compose-content): the exact property combo of
    // every commit — the field-by-field diff against the painter's
    // known-good (obj=plane, FB_ID only, flags=0) is how a wrong
    // binding would show up. First 60 commits in full, then 1-in-25.
    static ATOM_TRACE_N: AtomicU32 = AtomicU32::new(0);
    let at = ATOM_TRACE_N.fetch_add(1, Ordering::Relaxed);
    // 110th (probe-retire): the ohhunt-gated bring-up trace was deleted
    // with the OH hunt-print family; the property walk remains.
    let trace_on = false;
    let mut trace = if trace_on {
        alloc::string::String::with_capacity(128)
    } else {
        alloc::string::String::new()
    };
    if trace_on {
        use core::fmt::Write as _;
        let _ = write!(
            &mut trace,
            "atom#{} flags={:#x} nobj={} ",
            at, flags, count_objs
        );
    }
    for oi in 0..count_objs {
        if trace_on {
            use core::fmt::Write as _;
            let _ = write!(&mut trace, "obj{}[", objs[oi]);
        }
        for _ in 0..counts[oi] as usize {
            if idx >= total {
                break;
            }
            let obj = objs[oi];
            let prop = props[idx];
            let value = values[idx];
            idx += 1;
            if trace_on {
                use core::fmt::Write as _;
                let _ = write!(&mut trace, "{}={:#x},", prop, value);
            }
            if obj == OBJ_PLANE && prop == PROP_PLANE_FB_ID {
                flip_fb = value as u32;
            }
            // ACTIVE / MODE_ID / CRTC_ID / zpos / OUT_FENCE_PTR: mode is
            // fixed, fences unsupported — accepted and ignored.
            let _ = (obj, value);
        }
        if trace_on {
            trace.push(']');
        }
    }
    if trace_on {
        if flags & DRM_MODE_ATOMIC_TEST_ONLY != 0 {
            trace.push_str(" TEST");
        }
        crate::pr_warn!("drm: {}", trace);
    }

    if flags & DRM_MODE_ATOMIC_TEST_ONLY != 0 {
        return 0; // validate only
    }

    if flip_fb != 0 {
        return present_fb(flip_fb);
    }
    0
}

// --- vblank ------------------------------------------------------------

/// Nominal vblank period (60 Hz), nanoseconds.
const VBLANK_NS: u64 = 16_666_666;
/// _DRM_VBLANK_RELATIVE.
const DRM_VBLANK_RELATIVE: u32 = 0x1;
/// _DRM_VBLANK_ABSOLUTE.
const DRM_VBLANK_TYPES_MASK: u32 = 0x3;
const DRM_VBLANK_EVENT: u32 = 0x400_0000;
/// _DRM_VBLANK_SECONDARY selects pipe 1 — only pipe 0 exists here, so it
/// is ignored (the composer only sets it for pipe-1 CRTCs).
const DRM_VBLANK_SECONDARY: u32 = 0x2000_0000;
const DRM_VBLANK_HIGH_CRTC_MASK: u32 = 0x3e;

fn vblank_seq_at(ns: u64) -> u64 {
    ns / VBLANK_NS
}

/// Sleep (interruptible) until `deadline_ns` (monotonic since boot).
/// Returns false when a signal interrupted the wait.
fn sleep_until_ns(deadline_ns: u64) -> bool {
    use crate::process::task::TaskState;

    if crate::drivers::timer::monotonic_ns_since_boot() >= deadline_ns {
        return true;
    }
    let current = match crate::sched::current() {
        Some(t) => t,
        None => return true,
    };
    // current() is this task's own safe handle (kfbflush discipline).
    let my_pid = current.pid();
    const NS_PER_JIFFY: u64 = 1_000_000_000 / (crate::config::KERNEL_HZ as u64);

    loop {
        if crate::drivers::timer::monotonic_ns_since_boot() >= deadline_ns {
            return true;
        }
        if crate::signal::signal_pending() {
            return false;
        }
        let remaining = deadline_ns.saturating_sub(crate::drivers::timer::monotonic_ns_since_boot());
        let target =
            crate::drivers::timer::get_jiffies() + remaining / NS_PER_JIFFY + 1;
        let timer_id = crate::timer::add_timer_wakeup(target, my_pid);
        if timer_id != 0 {
            current.set_state(TaskState::new(TaskState::INTERRUPTIBLE));
            if crate::drivers::timer::get_jiffies() >= target {
                current.set_state(TaskState::new(TaskState::RUNNING));
                crate::sched::dequeue_task(current);
                crate::timer::del_timer(timer_id);
            } else {
                crate::arch::cpu::restore_irq(true);
                crate::sched::schedule();
                if crate::timer::timer_pending(timer_id) {
                    crate::timer::del_timer(timer_id);
                }
            }
        } else {
            crate::sched::schedule();
        }
    }
}

/// WAIT_VBLANK: timer-driven 60 Hz vblank model (no real display IRQ in
/// virtio-gpu 2D mode). Relative waits sleep to the next boundary,
/// sequence 0 returns the current counter immediately.
fn wait_vblank(arg: usize) -> i64 {
    let Some(mut b) = copy_in::<24>(arg, 24) else { return -14 };
    let req_type = rdu32(&b, 0);
    let req_seq = rdu32(&b, 4);

    if req_type & DRM_VBLANK_EVENT != 0 {
        return -22; // no drm_event read() path
    }
    // Reject only unknown type/flag bits (SECONDARY/HIGH_CRTC are pipe
    // selectors — irrelevant on the single pipe, tolerated).
    const KNOWN_FLAGS: u32 =
        DRM_VBLANK_EVENT | DRM_VBLANK_SECONDARY | DRM_VBLANK_HIGH_CRTC_MASK | 0x800_0000; /* _DRM_VBLANK_SIGNAL */
    if req_type & !DRM_VBLANK_TYPES_MASK & !KNOWN_FLAGS != 0 {
        return -22;
    }

    let now_ns = crate::drivers::timer::monotonic_ns_since_boot();
    let now_seq = vblank_seq_at(now_ns);
    let target_seq = if req_type & DRM_VBLANK_TYPES_MASK == DRM_VBLANK_RELATIVE {
        now_seq + req_seq as u64
    } else {
        // ABSOLUTE: a past sequence reports the current one.
        (req_seq as u64).max(now_seq)
    };
    if target_seq > now_seq {
        let deadline = target_seq * VBLANK_NS;
        if !sleep_until_ns(deadline) {
            return -4; // EINTR
        }
    }

    let fired_ns = crate::drivers::timer::monotonic_ns_since_boot();
    let fired_seq = vblank_seq_at(fired_ns);
    wru32(&mut b, 0, req_type & DRM_VBLANK_TYPES_MASK);
    wru32(&mut b, 4, fired_seq as u32);
    wru64(&mut b, 8, (fired_ns / 1_000_000_000) as u64); // tval_sec
    wru64(&mut b, 16, ((fired_ns % 1_000_000_000) / 1000) as u64); // tval_usec
    if !copy_out(arg, &b, 24) {
        return -14;
    }
    0
}

// ============================================================================
// mmap resolution (called from the mmap syscall path)
// ============================================================================

/// Resolve an mmap on a DRM file into a (phys, len, gem id) triple the
/// syscall path maps. `offset` is 0 for prime fds (their private GEM) or
/// the fake offset from MAP_DUMB for /dev/dri nodes. The id is what the
/// mapping's VMA carries as `vm_private` (GEM_VM_OPS): the caller must
/// stamp it on the VMA before the record's `open` so the object outlives
/// the mapping (INV-VMA-5).
pub fn gem_mmap_resolve(
    file: &crate::fs::file::File,
    offset: u64,
    len: usize,
) -> Option<(u64, usize, u32)> {
    // Bring-up trace (compose-content): who maps which GEM — RS's
    // llvmpipe must map the SAME objects the composer flips.
    // 110th (probe-retire): the ohhunt-gated bring-up trace was deleted
    // with the OH hunt-print family.
    static MMAP_TRACE_N: AtomicU32 = AtomicU32::new(0);
    let mt = MMAP_TRACE_N.fetch_add(1, Ordering::Relaxed);
    let trace = false;
    if is_prime_file(file) {
        let gem = prime_file_gem(file)?;
        // dma_buf_mmap: the mapping must lie inside the buffer. The
        // offset was added to the physical base unchecked — any offset
        // mapped arbitrary guest memory into the caller.
        if offset >= gem.size as u64 {
            return None;
        }
        let n = len.min(gem.size - offset as usize);
        if trace {
            crate::pr_warn!(
                "drm: prime mmap#{} pid={} gem={} off={:#x} len={} -> phys={:#x}",
                mt,
                crate::process::current_pid(),
                gem.id,
                offset,
                n,
                gem.phys
            );
        }
        return Some((gem.phys + offset, n, gem.id));
    }
    if is_drm_file(file) {
        let handle = (offset >> 12) as u32;
        let gem = {
            let st = DRM_STATE.lock_irqsave();
            st.gems.get(&handle).cloned()
        }?;
        let off = offset & 0xfff;
        let n = len.min(gem.size.saturating_sub(off as usize));
        if trace {
            crate::pr_warn!(
                "drm: node mmap#{} gem={} off={:#x} len={} -> phys={:#x}",
                mt,
                gem.id,
                offset,
                n,
                gem.phys
            );
        }
        return Some((gem.phys + off, n, gem.id));
    }
    None
}

// ============================================================================
// init
// ============================================================================

/// Register the DRM character devices and create the /dev/dri nodes.
/// Called after the GPU framebuffer came up (the flip path needs the
/// virtio-gpu device).
pub fn init_drm() -> Result<(), ()> {
    crate::fs::devfs::registry::register_char_device(DEV_DRM_CARD0, &DRM_OPS)?;
    crate::fs::devfs::registry::register_char_device(DEV_DRM_RENDER, &DRM_OPS)?;

    crate::fs::devfs::mkdir("dri")?;
    crate::fs::devfs::mknod("dri/card0", DEV_DRM_CARD0, 0o666)?;
    crate::fs::devfs::mknod("dri/renderD128", DEV_DRM_RENDER, 0o666)?;

    // DrmDisplay::SetDisplayPowerStatus opens /dev/graphics/fb0 and
    // FBIOBLANKs it; alias the existing fb0 node (the OH power-state
    // path reports NOT_SUPPORT when it is missing).
    crate::fs::devfs::mkdir("graphics")?;
    crate::fs::devfs::mknod("graphics/fb0", crate::fs::dev_t::DEV_FB0, 0o666)?;

    // sysfs class entries for the DRM nodes, rooted at the virtio-gpu
    // PCI function: /sys/class/drm/{card0,renderD128} +
    // /sys/dev/char/226:{0,128} + the PCI device dir libdrm's
    // drmGetDevice(fd) walk needs (see register_drm_device).
    let slot_name = gpu_pci_slot_name();
    crate::fs::sysfs::register_drm_device(&slot_name);

    crate::pr_info!(
        "drm: /dev/dri/card0 + renderD128 registered (crtc={} conn={} enc={} plane={})",
        OBJ_CRTC,
        OBJ_CONNECTOR,
        OBJ_ENCODER,
        OBJ_PLANE
    );
    Ok(())
}

/// PCI_SLOT_NAME of the probed virtio-gpu function ("0000:00:0b.0"),
/// derived from the device's ECAM address. "0000:00:00.0" when the BDF
/// cannot be recovered (the sysfs tree still gets a consistent shape).
fn gpu_pci_slot_name() -> alloc::string::String {
    use core::fmt::Write as _;
    let bdf = crate::drivers::gpu::with_gpu_device(|dev| {
        let off = dev.pci_ecam_addr().wrapping_sub(crate::drivers::pci::ecam_base());
        (
            ((off >> 20) & 0xff) as u8,
            ((off >> 15) & 0x1f) as u8,
            ((off >> 12) & 0x7) as u8,
        )
    });
    let mut s = alloc::string::String::new();
    let _ = match bdf {
        Some((bus, slot, func)) => write!(s, "0000:{:02x}:{:02x}.{}", bus, slot, func),
        None => write!(s, "0000:00:00.0"),
    };
    s
}
