//! `unhandled_signal`: whether a synchronous signal will take its
//! default action, as far as the kernel can tell (the rule behind the
//! reference's `show_signal_msg`, which prints a segfault only for an
//! unhandled one).
//!
//! The unit-test runner has no signal state of its own, so the rule is
//! tested apart from the current task, as a decision table.

/// kernel/signal.c `unhandled_signal()`: the default and the ignore
/// disposition count as unhandled, a handler does not, the global init
/// always counts, and a dying or traced task does not.
pub fn test_unhandled_signal_rule() {
    use crate::signal::unhandled_signal;
    use crate::tests::{test_fail, test_group_start};

    const NAME: &str = "signal: unhandled_signal follows the reference's four rules";
    test_group_start(NAME);

    // (global init, handler installed, fatal signal pending, traced)
    const ROWS: [(bool, bool, bool, bool, bool); 8] = [
        (false, false, false, false, true), // default disposition
        (true, true, false, false, true), // the global init, whatever its disposition
        (false, true, false, false, false), // a handler
        (false, false, true, false, false), // dying: new signals are taken as ignored
        (false, false, false, true, false), // traced: the tracer decides
        (false, true, true, true, false), // a handler, dying and traced
        (true, false, true, true, true), // the global init again
        (false, false, false, false, true), // the ignore disposition is like the default
    ];
    for (i, &(init, handler, dying, traced, want)) in ROWS.iter().enumerate() {
        if unhandled_signal(init, handler, dying, traced) != want {
            test_fail(NAME, &alloc::format!("row {} of the decision table", i + 1));
            return;
        }
    }
    crate::tests::test_pass(NAME);
}
