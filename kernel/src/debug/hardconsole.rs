//! NMI/irqsafe-context raw console writers — no locks, no printk ring,
//! no allocation. Shared by every in-context diagnostic that must print
//! while the console/printk path may be wedged or interrupt-unsafe:
//! the dlspin last-gasp bundle and the NMI hard-lockup splat.
//!
//! All functions are 100% safe code: the raw writes go through
//! console::putchar_no_lock / puts_bytes_no_lock (the lock-free writer
//! family), symbol resolution through ksyms::lookup without a String.

/// Raw byte write (UART, no locks, IRQ-off and NMI safe).  Goes through
/// `uart_putc_raw`, NOT `putchar_no_lock`: the latter compiles to a no-op
/// in release builds, which silently blanked every NMI-context report
/// (hard lockup splat, NMI backtrace, #DF dump) on release kernels.
#[cfg(any(feature = "debug-dlspin", feature = "x86_64"))]
pub(crate) fn putc(b: u8) {
    crate::console::uart_putc_raw(b);
}

/// Batched TX (one bounded THRE wait per burst): ~16x less UART
/// register traffic than per-byte putc, and far smaller interleave
/// windows when another CPU chats raw-serial at the same time (same
/// lock-free writer family).
#[cfg(any(feature = "debug-dlspin", feature = "x86_64"))]
pub(crate) fn put_lit(s: &[u8]) {
    crate::console::Uart::new().puts_batch(s);
}

#[cfg(any(feature = "debug-dlspin", feature = "x86_64"))]
pub(crate) fn put_hex(v: u64) {
    let mut shift = 64;
    while shift > 0 {
        shift -= 4;
        let nibble = (v >> shift) & 0xF;
        putc(if nibble < 10 {
            b'0' + nibble as u8
        } else {
            b'a' + (nibble - 10) as u8
        });
    }
}

#[cfg(any(feature = "debug-dlspin", feature = "x86_64"))]
pub(crate) fn put_dec(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut n = 0;
    loop {
        buf[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while n > 0 {
        n -= 1;
        putc(buf[n]);
    }
}

#[cfg(feature = "debug-dlspin")]
pub(crate) fn put_dec_i(v: i64) {
    if v < 0 {
        putc(b'-');
        put_dec(v.unsigned_abs());
    } else {
        put_dec(v as u64);
    }
}

/// Print `name+0xoff/0xsize` for a code address WITHOUT allocating
/// (`ksyms::format_symbol` returns a String — the heap may be the
/// wedged subsystem). `?` when the table cannot resolve it.
#[cfg(any(feature = "debug-dlspin", feature = "x86_64"))]
pub(crate) fn put_sym(pc: u64) {
    match crate::debug::ksyms::lookup(pc) {
        Some((name, addr, size)) => {
            put_lit(name.as_bytes());
            putc(b'+');
            put_hex(pc - addr);
            if size > 0 {
                putc(b'/');
                put_hex(size);
            }
        }
        None => put_lit(b"?"),
    }
}
