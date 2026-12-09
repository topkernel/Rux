//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The capability sets an exec gives the new program (tests/capability_exec.rs).
//!
//! `Cred::exec_capability_sets` is the reference's `cap_bprm_creds_from_file`
//! for a file without file capabilities and without the setuid and setgid
//! bits. Without file capabilities the file's permitted set and the file's
//! inheritable set are both empty:
//!
//! ```text
//! pP' = (X & fP) | (pI & fI) | pA'    = pA'
//! pE' = pA', or pP' when the new effective id is root
//! pA' = pA, pI' = pI
//! ```
//!
//! Root (the new effective or real id is 0) also gets the bounding set and
//! the inheritable set into pP'.
//!
//! The exec path used to keep the permitted set of the caller. init starts
//! every service with the keep-caps bit set and switches the child from
//! root to the id of the service, so a service that declares no
//! capability exec'd with the full permitted set, and `capset(effective =
//! permitted)` handed it every capability in effect (measured on the OH
//! image: the call returned 0 and the effective set became
//! 000001ffffffffff).

use alloc::format;
use crate::process::task::{
    Cred, SECBIT_KEEP_CAPS, SECBIT_KEEP_CAPS_LOCKED, SECBIT_NOROOT,
    SECBIT_NO_SETUID_FIXUP, SECBIT_NO_SETUID_FIXUP_LOCKED,
};
use crate::security::capability::Cap;
use crate::security::capability::{CAP_KILL, CAP_SYS_ADMIN, CAP_SYS_PTRACE};
use super::{test_fail, test_group_start, test_pass};

const NAME: &str = "capability sets after an exec";
/// What init sets on each of its services before it switches the id
/// (the value read with PR_GET_SECUREBITS in a service of the OH image).
const SERVICE_BITS: u32 =
    SECBIT_KEEP_CAPS | SECBIT_KEEP_CAPS_LOCKED | SECBIT_NO_SETUID_FIXUP | SECBIT_NO_SETUID_FIXUP_LOCKED;

fn caps(ids: &[u32]) -> Cap {
    let mut set = Cap::EMPTY;
    for &id in ids {
        set.set(id);
    }
    set
}

/// init's child after the switch from root to `uid`: the sets of init,
/// the secure bits of a service.
fn switched_from_root(uid: u32) -> Cred {
    let mut cred = Cred::new_init();
    cred.uid = uid;
    cred.euid = uid;
    cred.suid = uid;
    cred.fsuid = uid;
    cred.securebits = SERVICE_BITS;
    cred
}

pub fn test_capability_exec() {
    test_group_start(NAME);

    macro_rules! check {
        ($name:expr, $cond:expr, $($arg:tt)*) => {
            if $cond {
                test_pass($name);
            } else {
                test_fail($name, &format!($($arg)*));
            }
        };
    }

    // ---- a service that declares no capability --------------------------------
    let cred = switched_from_root(3012);
    let (permitted, effective) = cred.exec_capability_sets();
    check!("exec capability sets: a service without declared capabilities gets none",
        permitted == Cap::EMPTY && effective == Cap::EMPTY,
        "permitted {:#x} effective {:#x}", permitted.bits(), effective.bits());

    // ---- a service that declares two: init puts them into the inheritable,
    // the permitted, the effective and the ambient set -------------------------
    let declared = caps(&[CAP_KILL, CAP_SYS_PTRACE]);
    let mut cred = switched_from_root(5523);
    cred.cap_inheritable = declared;
    cred.cap_permitted = declared;
    cred.cap_effective = declared;
    cred.cap_ambient = declared;
    let (permitted, effective) = cred.exec_capability_sets();
    check!("exec capability sets: the declared capabilities of a service stay permitted and effective",
        permitted == declared && effective == declared,
        "permitted {:#x} effective {:#x}", permitted.bits(), effective.bits());

    // ---- the inheritable set alone reaches nothing without a file that
    // carries it -------------------------------------------------------------------
    let only_kill = caps(&[CAP_KILL]);
    let mut cred = switched_from_root(5523);
    cred.cap_inheritable = only_kill;
    cred.cap_permitted = only_kill;
    cred.cap_effective = only_kill;
    let (permitted, effective) = cred.exec_capability_sets();
    check!("exec capability sets: an inherited capability alone is neither permitted nor in effect",
        permitted == Cap::EMPTY && effective == Cap::EMPTY,
        "permitted {:#x} effective {:#x}", permitted.bits(), effective.bits());

    // ---- the ambient set is in effect and in the permitted set -----------------
    let mut cred = switched_from_root(5523);
    cred.cap_inheritable = only_kill;
    cred.cap_ambient = only_kill;
    let (permitted, effective) = cred.exec_capability_sets();
    check!("exec capability sets: an ambient capability is in effect",
        permitted == only_kill && effective == only_kill,
        "permitted {:#x} effective {:#x}", permitted.bits(), effective.bits());

    // ---- root --------------------------------------------------------------------
    let cred = Cred::new_init();
    let (permitted, effective) = cred.exec_capability_sets();
    check!("exec capability sets: root keeps the bounding set in effect",
        permitted == Cap::FULL && effective == Cap::FULL,
        "permitted {:#x} effective {:#x}", permitted.bits(), effective.bits());

    let without_admin = Cap::FULL.complement().union(caps(&[CAP_SYS_ADMIN])).complement();
    let mut cred = Cred::new_init();
    cred.cap_bounding = without_admin;
    let (permitted, effective) = cred.exec_capability_sets();
    check!("exec capability sets: what left the bounding set of root stays out",
        permitted == without_admin && effective == without_admin
            && !permitted.has(CAP_SYS_ADMIN),
        "permitted {:#x} effective {:#x}", permitted.bits(), effective.bits());

    // real id 0 and another effective id: the permitted set is that of
    // root, the effective set is the ambient set only
    let mut cred = Cred::new_init();
    cred.euid = 3012;
    cred.suid = 3012;
    cred.fsuid = 3012;
    let (permitted, effective) = cred.exec_capability_sets();
    check!("exec capability sets: real id 0 and effective id 3012 gives the permitted set of root and no capability in effect",
        permitted == Cap::FULL && effective == Cap::EMPTY,
        "permitted {:#x} effective {:#x}", permitted.bits(), effective.bits());

    // SECBIT_NOROOT: root is not privileged
    let mut cred = Cred::new_init();
    cred.securebits = SECBIT_NOROOT;
    let (permitted, effective) = cred.exec_capability_sets();
    check!("exec capability sets: with SECBIT_NOROOT root gets the inheritable and the ambient set",
        permitted == Cap::EMPTY && effective == Cap::EMPTY,
        "permitted {:#x} effective {:#x}", permitted.bits(), effective.bits());

    // ---- nothing of the caller is changed ------------------------------------
    let mut cred = switched_from_root(5523);
    cred.cap_inheritable = declared;
    cred.cap_ambient = declared;
    let before = cred.clone();
    let _ = cred.exec_capability_sets();
    check!("exec capability sets: the caller's sets are read, not changed",
        cred.cap_permitted == before.cap_permitted
            && cred.cap_effective == before.cap_effective
            && cred.cap_inheritable == before.cap_inheritable
            && cred.cap_ambient == before.cap_ambient
            && cred.securebits == before.securebits
            && cred.keepcaps == before.keepcaps,
        "the caller changed");
}
