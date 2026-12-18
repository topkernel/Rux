//! The automatic reap of `exit_notify`: the answer to the parent's
//! disposition of SIGCHLD, and the flag bits of the deferred exit
//! notification slot that carry it.
#![forbid(unsafe_code)]
use super::{test_fail, test_group_start, test_pass};
use crate::process::exit::autoreap_decision;
use crate::sched::sched::{unpack_notify, NOTIFY_NO_SIGNAL};
use crate::signal::{SigAction, SigFlags, Signal};

fn handler_with(flag: u64) -> SigAction {
    SigAction {
        sa_handler: 0x400000,
        sa_flags: SigFlags::new(flag),
        sa_mask: 0,
        sa_restorer: 0,
    }
}

pub fn test_exit_autoreap() {
    test_group_start("exit autoreap");
    let chld = Signal::SIGCHLD as u8;
    let usr2 = Signal::SIGUSR2 as u8;
    let ignored = SigAction::ignore();
    let default = SigAction::new();
    let nowait = SigFlags::SA_NOCLDWAIT;
    let mut default_nowait = default;
    default_nowait.sa_flags = SigFlags::new(nowait);
    let rows: [(&str, u8, bool, Option<SigAction>, Option<bool>); 9] = [
        ("SIG_IGN releases the child and sends nothing", chld, false, Some(ignored), Some(true)),
        ("SIG_DFL with SA_NOCLDWAIT releases it and sends SIGCHLD", chld, false, Some(default_nowait), Some(false)),
        ("a handler with SA_NOCLDWAIT releases it and sends SIGCHLD", chld, false, Some(handler_with(nowait)), Some(false)),
        ("a handler without the flag leaves a zombie", chld, false, Some(handler_with(0)), None),
        ("SIG_DFL without the flag leaves a zombie", chld, false, Some(default), None),
        ("another exit signal is left a zombie", usr2, false, Some(ignored), None),
        ("a traced child is left a zombie", chld, true, Some(ignored), None),
        ("no disposition read leaves a zombie", chld, false, None, None),
        ("the ignore flag next to a traced child changes nothing", chld, true, Some(handler_with(nowait)), None),
    ];
    for (name, exit_signal, traced, action, want) in rows {
        let got = autoreap_decision(exit_signal, traced, action);
        if got == want {
            test_pass(name);
        } else {
            test_fail(name, &alloc::format!("got {:?}", got));
        }
    }

    // The same question put to a real signal state, which is where the
    // failure of 2026-12-18 lived: the fresh state held SIGCHLD at
    // SIG_IGN, so every parent read as one that waits for nothing and
    // every wait answered ECHILD.
    let rows: [(&str, Option<bool>); 3] = [
        ("a fresh signal state leaves the child a zombie", None),
        ("a handler for SIGCHLD leaves the child a zombie", None),
        ("SIG_IGN set by sigaction releases the child and sends nothing", Some(true)),
    ];
    let setups: [Option<SigAction>; 3] = [None, Some(handler_with(0)), Some(SigAction::ignore())];
    for ((name, want), setup) in rows.iter().zip(setups.iter()) {
        let state = crate::signal::SignalStruct::new();
        if let Some(action) = setup {
            let _ = state.set_action(Signal::SIGCHLD as i32, *action);
        }
        let got = autoreap_decision(chld, false, state.get_action(Signal::SIGCHLD as i32));
        if got == *want {
            test_pass(name);
        } else {
            test_fail(name, &alloc::format!("got {:?}", got));
        }
    }

    // exec keeps an explicit SIG_IGN and returns everything else to
    // SIG_DFL (flush_signal_handlers).
    let state = crate::signal::SignalStruct::new();
    let _ = state.set_action(Signal::SIGCHLD as i32, SigAction::ignore());
    state.flush_handlers(false);
    let kept = state.get_action(Signal::SIGCHLD as i32);
    let state = crate::signal::SignalStruct::new();
    let _ = state.set_action(Signal::SIGCHLD as i32, handler_with(0));
    state.flush_handlers(false);
    let reset = state.get_action(Signal::SIGCHLD as i32);
    let fresh = crate::signal::SignalStruct::new();
    fresh.flush_handlers(false);
    let still_default = fresh.get_action(Signal::SIGCHLD as i32);
    if kept.map(|a| a.action()) == Some(crate::signal::SigActionKind::Ignore)
        && reset.map(|a| a.action()) == Some(crate::signal::SigActionKind::Default)
        && still_default.map(|a| a.action()) == Some(crate::signal::SigActionKind::Default)
        && autoreap_decision(chld, false, kept) == Some(true)
        && autoreap_decision(chld, false, reset).is_none()
    {
        test_pass("after exec only an explicit SIG_IGN releases a child");
    } else {
        test_fail("after exec only an explicit SIG_IGN releases a child", "dispositions after exec");
    }

    // The slot: the flag does not touch the parent pid, and the child
    // half reads 0 where a wake-only slot has it.
    let wake_only = crate::sched::sched::pack_notify(0xFFFF_FFFF, 0) | NOTIFY_NO_SIGNAL;
    let signalled = crate::sched::sched::pack_notify(0xFFFF_FFFF, 0x7FFF_FFFF);
    if unpack_notify(wake_only) == (0xFFFF_FFFF, 0)
        && (wake_only & NOTIFY_NO_SIGNAL) != 0
        && unpack_notify(signalled) == (0xFFFF_FFFF, 0x7FFF_FFFF)
        && (signalled & NOTIFY_NO_SIGNAL) == 0
    {
        test_pass("notification slot: the wake-only flag leaves the parent pid whole");
    } else {
        test_fail("notification slot: the wake-only flag leaves the parent pid whole", "bad unpack");
    }
}
