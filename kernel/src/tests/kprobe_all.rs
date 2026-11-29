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

use alloc::string::ToString;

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
    use alloc::string::ToString;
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
        #[cfg(not(target_arch = "aarch64"))]
        test_ftrace_function();
        #[cfg(not(target_arch = "aarch64"))]
        test_ftrace_graph();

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
        // The tracefs per-event files exist in the tree (the guest
        // reads them through the alias mount).
        let root = crate::fs::tracefs::tracefs_root().expect("tracefs root");
        let tree_has = |names: &[&str]| -> bool {
            let mut cur = root.clone();
            for n in names {
                let child = cur.children.lock().get(*n).cloned();
                match child {
                    Some(c) => cur = c,
                    None => return false,
                }
            }
            true
        };
        assert!(
            tree_has(&["events", "kprobes", "life", "enable"]),
            "the dynamic event's tracefs files must exist"
        );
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

    fn test_ftrace_function() {
        // Filter to the two test targets, select the function tracer,
        // call, and expect `func <- caller` records in the ring.
        trace::set_tracing_on(true);
        trace::clear();
        let globs = alloc::vec::Vec::from([
            "kprobe_test_target".to_string(),
            "kprobe_test_ret".to_string(),
        ]);
        trace::ftrace::set_filter(&globs);
        assert_eq!(trace::ftrace::set_tracer("function"), 0);
        // The filter took effect (the marker registry holds the globs).
        assert_eq!(trace::ftrace::filter_globs(), globs);

        let r = kprobe_test_target(3, 4);
        assert_eq!(r, 7);
        let _ = kprobe_test_ret(6);

        let ip = kprobe_test_target as usize as u64;
        let ret_ip = kprobe_test_ret as usize as u64;
        let hits = trace::snapshot().into_iter().filter(|rec| {
            rec.event_id == trace::ftrace::FUNC_ID
                && (rec.args[0] == ip || rec.args[0] == ret_ip)
        });
        let mut target_hit = false;
        let mut caller_named = false;
        for rec in hits {
            target_hit = true;
            // The caller column carries a kallsyms-resolvable address
            // (the record captured SOMETHING on the parent slot).
            if rec.args[1] != 0 {
                caller_named = true;
            }
        }
        assert!(target_hit, "function-trace record for the filtered target");
        assert!(caller_named, "caller address captured");

        // Back to nop: the probe bytes leave the text (the next direct
        // call must not record).
        assert_eq!(trace::ftrace::set_tracer("nop"), 0);
        trace::clear();
        let before = trace::records_buffered();
        let _ = kprobe_test_target(1, 1);
        assert_eq!(trace::records_buffered(), before, "nop tracer records nothing");

        trace::ftrace::set_filter(&[]);
        crate::println!("test: ftrace function tracer ok");
    }

    fn test_ftrace_graph() {
        // function_graph on one target: the call must yield an entry
        // record (`func() {`) and an exit record (depth + duration).
        trace::set_tracing_on(true);
        let globs = alloc::vec::Vec::from(["kprobe_test_ret".to_string()]);
        trace::ftrace::set_filter(&globs);
        assert_eq!(trace::ftrace::set_tracer("function_graph"), 0);
        trace::clear();

        let r = kprobe_test_ret(11);
        assert_eq!(r, 33);

        let ret_ip = kprobe_test_ret as usize as u64;
        let entries = trace::snapshot().into_iter().filter(|rec| {
            rec.event_id == trace::ftrace::GRAPH_ENTRY_ID && rec.args[0] == ret_ip
        });
        let exits = trace::snapshot().into_iter().filter(|rec| {
            rec.event_id == trace::ftrace::GRAPH_EXIT_ID && rec.args[0] == ret_ip
        });
        let n_entry = entries.count();
        let n_exit = exits.count();
        assert_eq!(n_entry, 1, "one graph entry record");
        assert_eq!(n_exit, 1, "one graph exit record");
        // The exit carries a sane (nonzero) duration.
        let dur = trace::snapshot()
            .into_iter()
            .find(|rec| rec.event_id == trace::ftrace::GRAPH_EXIT_ID)
            .map(|rec| rec.args[2])
            .unwrap_or(0);
        assert!(dur > 0, "graph exit duration nonzero");

        assert_eq!(trace::ftrace::set_tracer("nop"), 0);
        trace::ftrace::set_filter(&[]);
        crate::println!("test: ftrace function_graph ok");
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
        let (ra, ro, rp) = kprobe::dbg_ret_state();
        if args[1] != 9 || args[4] != 27 {
            crate::tests::test_fail(
                "kretprobe relay",
                &alloc::format!(
                    "args1={} args4={} want=9/27 trampoline: a0={:#x} orig={:#x} pop={}",
                    args[1],
                    args[4],
                    ra,
                    ro,
                    rp
                ),
            );
        } else {
            crate::tests::test_pass("kretprobe entry-arg + retval relay");
        }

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
