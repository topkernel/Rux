//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! Trace-filter expression engine tests (Q1): the parser/evaluator of
//! trace/trace_filter.rs against a sched_switch-shaped record — the
//! numeric operator set, &&/||/parens/! logic, string ==/!= and the ~
//! glob forms, and the reference error-wording matrix.

#![forbid(unsafe_code)]

use super::{test_fail, test_group_start, test_pass};
use crate::trace::filter;

/// Compile an expression against the test field table and evaluate it
/// on the sched_switch-shaped record (common_pid=7, prev "bash"/120/
/// 10/0, next "swapper/0"/0).
fn eval_on(text: &str) -> Result<bool, &'static str> {
    filter::tests::compile_and_eval(text)
}

fn expect_pass(name: &str, expr: &str) {
    match eval_on(expr) {
        Ok(true) => test_pass(name),
        Ok(false) => test_fail(name, "expression parsed but did not match the record"),
        Err(e) => test_fail(name, e),
    }
}

fn expect_fail(name: &str, expr: &str) {
    if eval_on(expr).is_ok() {
        test_fail(name, "expression unexpectedly parsed/evaluated");
    } else {
        test_pass(name);
    }
}

/// The expression parses and evaluates FALSE on the record (the
/// negative-match half of expect_pass).
fn expect_no_match(name: &str, expr: &str) {
    match eval_on(expr) {
        Ok(false) => test_pass(name),
        Ok(true) => test_fail(name, "expression unexpectedly matched the record"),
        Err(e) => test_fail(name, e),
    }
}

/// The suite entry (run_all_tests calls this group).
pub fn test_trace_filter() {
    // --- numeric operators (the reference's == != < <= > >= &) ---
    test_group_start("trace-filter-num");
    expect_pass("filter-num-eq", "prev_pid == 120");
    expect_pass("filter-num-ne", "prev_pid != 121");
    expect_pass("filter-num-lt", "prev_pid < 121");
    expect_pass("filter-num-le", "prev_pid <= 120");
    expect_pass("filter-num-gt", "prev_pid > 119");
    expect_pass("filter-num-ge", "prev_pid >= 120");
    expect_pass("filter-num-band", "prev_pid & 8");
    expect_pass("filter-num-band-zero-false", "!prev_pid & 7");
    expect_pass("filter-num-hex", "prev_pid == 0x78");
    expect_pass("filter-num-octal", "prev_pid == 0170");
    expect_pass("filter-num-common-pid", "common_pid == 7");
    expect_pass("filter-num-signed-minus", "!prev_pid == -1");

    // --- logic combination (&& binds tighter than ||) + parens + ! ---
    test_group_start("trace-filter-logic");
    expect_pass("filter-logic-and", "prev_pid == 120 && next_pid == 0");
    // !(120 == 120) is false, so the conjunction is false — the
    // negation inverts the PREDICATE, not the whole expression.
    expect_no_match("filter-logic-and-false", "!prev_pid == 120 && next_pid == 0");
    expect_pass("filter-logic-or", "prev_pid == 1 || next_pid == 0");
    expect_pass(
        "filter-logic-precedence",
        "prev_pid == 1 || prev_pid == 120 && next_pid == 0",
    );
    expect_pass(
        "filter-logic-precedence-neg",
        "!prev_pid == 1 || prev_pid == 120 && next_pid == 9",
    );
    expect_pass(
        "filter-logic-parens",
        "(prev_pid == 1 || prev_pid == 120) && next_pid == 0",
    );
    expect_pass("filter-logic-not", "!(prev_pid == 1 || next_pid == 9)");

    // --- string == / != / ~ (glob classification) ---
    test_group_start("trace-filter-string");
    expect_pass("filter-str-eq", "prev_comm == \"bash\"");
    expect_pass("filter-str-ne", "prev_comm != \"sh\"");
    expect_pass("filter-str-ne-false", "!prev_comm != \"bash\"");
    expect_pass("filter-str-glob-front", "prev_comm ~ \"ba*\"");
    expect_pass("filter-str-glob-end", "prev_comm ~ \"*ash\"");
    expect_pass("filter-str-glob-middle", "prev_comm ~ \"*as*\"");
    expect_pass("filter-str-glob-qmark", "prev_comm ~ \"?ash\"");
    expect_pass("filter-str-glob-class", "prev_comm ~ \"[bp]ash\"");
    // [!b] excludes the leading 'b' — "bash" cannot match.
    expect_no_match("filter-str-glob-class-neg", "prev_comm ~ \"[!b]ash\"");
    expect_pass("filter-str-glob-neg-pattern", "prev_comm ~ \"!zz*\"");
    expect_pass("filter-str-glob-pat-neg-miss", "!prev_comm ~ \"!ba*\"");
    expect_pass("filter-str-next", "next_comm ~ \"swap*\"");

    // --- parse errors (the reference err_text wording) ---
    test_group_start("trace-filter-parse-errors");
    expect_fail("filter-err-field", "nosuch == 1");
    expect_fail("filter-err-op", "prev_pid = 1");
    expect_fail("filter-err-triple-eq", "prev_pid === 1");
    expect_fail("filter-err-short-rhs", "prev_pid ==");
    expect_fail("filter-err-num-field-str", "prev_pid == \"x\"");
    expect_fail("filter-err-str-field-num", "prev_comm == 1");
    expect_fail("filter-err-str-glob-num", "prev_comm ~ 1");
    expect_fail("filter-err-quote", "prev_comm == \"unterminated");
    expect_fail("filter-err-bare-word", "prev_pid == bash");
    expect_fail("filter-err-intval", "prev_pid == 12x");
    expect_fail("filter-err-open-paren", "(prev_pid == 1");
    expect_fail("filter-err-close-paren", "prev_pid == 1)");
    expect_fail("filter-err-junk-tail", "prev_pid == 1 junk");
    expect_fail("filter-err-dangling-band", "prev_pid &");
}
