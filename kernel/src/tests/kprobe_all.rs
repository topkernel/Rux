//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! ACTIVE instrumentation self-test (kernel/src/tests/kprobe_all.rs):
//! the kprobe/kretprobe engines probe a dedicated test function and
//! verify the hit, the captured arguments and the kretprobe exit relay
//! — the same drill the guest-side flow performs, in-kernel.
//!
//! x86_64 runs the full breakpoint-step-rearm path (int3 + #DB).
//! riscv64 runs the ebreak + instruction-simulation path. aarch64 has
//! no probe backend in this lane (install returns EOPNOTSUPP) — the
//! parser/table tests still run there.

#![allow(dead_code)]

/// The probe target: a no-mangle, never-inlined function whose args
/// and return value are fully observable.
#[no_mangle]
#[inline(never)]
pub extern "C" fn kprobe_test_target(a: u64, b: u64) -> u64 {
    // Touch both args so no register goes dead.
    let s = a.wrapping_add(b);
    if s == u64::MAX {
        0
    } else {
        s
    }
}

/// The kretprobe target: separate symbol so the two probes never share
/// an address.
#[no_mangle]
#[inline(never)]
pub extern "C" fn kprobe_test_ret(a: u64) -> u64 {
    a.wrapping_mul(3)
}

#[cfg(feature = "debug-active")]
mod active {
    use crate::trace::kprobe::{self, Cmd};
    use crate::trace::{self, TRACE_ARGS};
    use super::{kprobe_test_ret, kprobe_test_target};

    fn parse(line: &str) -> Result<kprobe::CreateSpec, i32> {
        match kprobe::parse_probe_line(line)? {
            Cmd::Create(spec) => Ok(spec),
            _ => Err(-22),
        }
    }

    /// Find the newest record for a dynamic event id with a captured
    /// first arg.
    fn find_record(id: u16, ip: u64) -> Option<[u64; TRACE_ARGS]> {
        trace::snapshot()
            .into_iter()
            .rev()
            .find(|r| r.event_id == id && r.args[0] == ip)
            .map(|r| r.args)
    }

    pub fn test_kprobe_all() {
        // The suite runs before the tracefs mounts with tracing off;
        // the ring checks below need the master switch.
        let tracing_was_on = trace::tracing_on();
        trace::set_tracing_on(true);

        test_parser();
        #[cfg(not(target_arch = "aarch64"))]
        test_probe_lifecycle();
        #[cfg(not(target_arch = "aarch64"))]
        test_hit_and_args();
        #[cfg(not(target_arch = "aarch64"))]
        test_kretprobe();

        if !tracing_was_on {
            trace::set_tracing_on(false);
        }
    }

    fn test_parser() {
        // The reference grammar's accepted forms.
        let spec = parse("p:t1 kprobe_test_target arg0:x64 arg1:x64").unwrap();
        assert_eq!(spec.event_name, "t1");
        assert_eq!(spec.symbol, "kprobe_test_target");
        assert_eq!(spec.offset, 0);
        assert_eq!(spec.fetch.len(), 2);
        assert!(matches!(spec.fetch[0].src, kprobe::FetchSrc::Arg(0)));
        assert_eq!(spec.fetch[0].ty, kprobe::FetchType::X64);

        let spec = parse("p:kprobes/t2 kprobe_test_target+0x10 n=arg0:x32").unwrap();
        assert_eq!(spec.event_name, "t2");
        assert_eq!(spec.offset, 0x10);
        assert!(matches!(spec.fetch[0].src, kprobe::FetchSrc::Arg(0)));
        assert_eq!(spec.fetch[0].name, "n");
        assert_eq!(spec.fetch[0].ty, kprobe::FetchType::X32);

        // The %REG spelling is arch-specific (the reference's register
        // names are the running arch's ABI names).
        #[cfg(target_arch = "x86_64")]
        {
            let spec = parse("p:kprobes/t2x kprobe_test_target n=%di:x32").unwrap();
            assert!(matches!(spec.fetch[0].src, kprobe::FetchSrc::Reg(0)));
            assert_eq!(spec.fetch[0].name, "n");
        }
        #[cfg(target_arch = "riscv64")]
        {
            let spec = parse("p:kprobes/t2x kprobe_test_target n=%a1:x32").unwrap();
            assert!(matches!(spec.fetch[0].src, kprobe::FetchSrc::Reg(1)));
            assert_eq!(spec.fetch[0].name, "n");
        }

        let spec = parse("r:t3 kprobe_test_ret $retval arg0:x64").unwrap();
        assert!(spec.retprobe);
        assert!(matches!(spec.fetch[0].src, kprobe::FetchSrc::Retval));

        // Refusals: bad kind, deref with a bad register, non-fetcharg
        // junk (parse level). `$retval` on a p-probe is a CREATE-level
        // refusal (the reference resolves it at registration too).
        assert!(kprobe::parse_probe_line("x:t kprobe_test_target").is_err());
        assert!(kprobe::parse_probe_line("p:t kprobe_test_target +0(%zz)").is_err());
        assert!(kprobe::parse_probe_line("p:t kprobe_test_target nosuch").is_err());
        match kprobe::parse_probe_line("p:t kprobe_test_target $retval") {
            Ok(Cmd::Create(spec)) => {
                assert_eq!(kprobe::create_probe(spec), Err(-22));
            }
            _ => panic!("retval-on-p line must parse"),
        }
        // Unknown SYMBOL is a create-time failure (ENOENT), not a
        // parse-time one — the reference resolves at registration too.
        match kprobe::parse_probe_line("p:t no_such_symbol_zzz") {
            Ok(Cmd::Create(spec)) => {
                assert_eq!(kprobe::create_probe(spec), Err(-2));
            }
            _ => panic!("unknown-symbol line must parse"),
        }
        assert!(parse("p:t1 kprobe_test_target arg0:x64").is_ok());

        // Delete-syntax lines parse to Cmd::Delete.
        assert!(matches!(
            kprobe::parse_probe_line("-:t1"),
            Ok(Cmd::Delete(ref n)) if n == "t1"
        ));
        crate::println!("test: kprobe parser ok");
    }

    fn test_probe_lifecycle() {
        // Create, list, delete.
        let spec = parse("p:life kprobe_test_target arg0:x64").unwrap();
        let id = kprobe::create_probe(spec).expect("create probe");
        assert!(id >= kprobe::DYN_ID_BASE);
        // Duplicate probe: EINVAL.
        let spec = parse("p:life2 kprobe_test_target").unwrap();
        assert_eq!(kprobe::create_probe(spec), Err(-22));
        // The event is in the dynamic registry.
        assert!(trace::dyn_event_by_id(id).is_some());
        // Delete.
        kprobe::delete_probe("life").expect("delete probe");
        // The event is gone; a stale id lookup misses.
        assert!(trace::dyn_event_by_id(id).is_none());
        // Deleting a non-existent probe: ENOENT.
        assert_eq!(kprobe::delete_probe("life"), Err(-2));
        crate::println!("test: kprobe lifecycle ok");
    }

    fn test_hit_and_args() {
        let spec = parse("p:hit kprobe_test_target arg0:x64 arg1:x64").unwrap();
        let id = kprobe::create_probe(spec).expect("create");
        let ev = trace::dyn_event_by_id(id).unwrap();
        // Arm the probe's own event switch (the guest does this via the
        // per-event enable file).
        ev.enabled.store(true, core::sync::atomic::Ordering::Relaxed);
        kprobe::set_probe_enabled("hit", true);
        trace::clear();

        // The call fires the int3 in-place; the dispatch records the
        // event synchronously.
        let r = kprobe_test_target(7, 5);
        assert_eq!(r, 12, "the probed function must run correctly");

        // The step-trap counters are x86-only (the riscv engine
        // simulates inline and re-arms inside the ebreak trap — no #DB).
        #[cfg(target_arch = "x86_64")]
        {
            let (i3, stp, rok, rmiss) = kprobe::dbg_counters();
            if rok == 0 {
                crate::tests::test_fail(
                    "kprobe step",
                    &alloc::format!("int3={} step={} rearm_ok={} miss={}", i3, stp, rok, rmiss),
                );
                return;
            }
        }

        let ip = super::kprobe_test_target as usize as u64;
        let args = find_record(id, ip).expect("probe record in the ring");
        assert_eq!(args[1], 7, "arg0 captured");
        assert_eq!(args[2], 5, "arg1 captured");
        // The probe re-armed: a second call hits again.
        let _ = kprobe_test_target(20, 22);
        let args = find_record(id, ip).expect("second-hit record");
        assert_eq!(args[1], 20);
        assert_eq!(args[2], 22);
        // The probe survived (active + hits counted).
        let hits = kprobe::list_text();
        assert!(hits.contains("hit") && hits.contains("hits=2"), "hits: {}", hits);

        kprobe::delete_probe("hit").unwrap();
        ev.enabled.store(false, core::sync::atomic::Ordering::Relaxed);
        crate::println!("test: kprobe hit+args ok");
    }

    fn test_kretprobe() {
        let spec = parse("r:ret kprobe_test_ret arg0:x64 $retval").unwrap();
        let id = kprobe::create_probe(spec).expect("create r");
        let ev = trace::dyn_event_by_id(id).unwrap();
        ev.enabled.store(true, core::sync::atomic::Ordering::Relaxed);
        kprobe::set_probe_enabled("ret", true);
        trace::clear();

        let r = kprobe_test_ret(9);
        assert_eq!(r, 27, "the probed function returns through the trampoline");

        let ip = super::kprobe_test_ret as usize as u64;
        let args = find_record(id, ip).expect("kretprobe exit record");
        assert_eq!(args[1], 9, "entry arg0 relayed");
        assert_eq!(args[4], 27, "$retval in slot 4");

        kprobe::delete_probe("ret").unwrap();
        ev.enabled.store(false, core::sync::atomic::Ordering::Relaxed);
        crate::println!("test: kretprobe exit relay ok");
    }
}

#[cfg(feature = "debug-active")]
pub fn test_kprobe_all() {
    crate::tests::test_group_start("kprobe_active");
    active::test_kprobe_all();
}

#[cfg(not(feature = "debug-active"))]
pub fn test_kprobe_all() {
    crate::tests::test_group_start("kprobe_active");
    crate::tests::test_pass("kprobe_active: compiled out (release build)");
}
