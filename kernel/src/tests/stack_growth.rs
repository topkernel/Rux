//! The rules of a downward growth (`VmaManager::stack_growth_refusal`),
//! as the reference applies them in `expand_downwards`: the new start is
//! not below the lowest mappable address, the grown mapping is at most
//! RLIMIT_STACK long, and it leaves a guard gap to the mapping below
//! unless that one grows down too or cannot be accessed.
//!
//! LTP mmap18 (2026-12-18): a thread stack mapped with MAP_GROWSDOWN did
//! not grow (the flag made no GROWSDOWN mapping), and the fault path
//! answered every growth from one lower bound of the main stack. With a
//! page mapped right below such a stack the reference refuses the
//! growth; this kernel grew up to the page. The system call and the
//! fault path are covered by LTP mmap18; the rule is driven here through
//! a `VmaManager` of two records, with the default RLIMIT_STACK table
//! among the inputs.

use crate::mm::page::{VirtAddr, PAGE_SIZE};
use crate::mm::vma::{StackGrowthRefusal, Vma, VmaFlags, VmaManager, VmaType, STACK_GUARD_GAP};
use crate::process::task::{default_rlimits, rlimit_res};

use super::{test_fail, test_group_start, test_pass};

const BASE: usize = 0x20_0000_0000;
const MIN_ADDR: usize = 0x1_0000;
const NO_LIMIT: u64 = u64::MAX;
const GROUP: &str = "mm: the rules of a downward growth";

const BELOW: usize = 16; // pages; the mapping under the hole
const HOLE: usize = 300; // pages between it and the stack
const STACK_PAGES: usize = 4;

fn stack_start() -> usize {
    BASE + (BELOW + HOLE) * PAGE_SIZE
}

fn stack_end() -> usize {
    stack_start() + STACK_PAGES * PAGE_SIZE
}

fn anonymous(start: usize, pages: usize, flags: u32) -> Vma {
    let mut v = Vma::new(
        VirtAddr::new(start),
        VirtAddr::new(start + pages * PAGE_SIZE),
        VmaFlags::from_bits(flags),
    );
    v.set_type(VmaType::Anonymous);
    v
}

/// A tree with the stack and, unless `below_flags` is `None`, one record
/// of `BELOW` pages under its hole.
fn tree(below_flags: Option<u32>) -> VmaManager {
    let mut m = VmaManager::new();
    if let Some(flags) = below_flags {
        m.add(anonymous(BASE, BELOW, flags)).expect("the test's records do not overlap");
    }
    m.add(anonymous(
        stack_start(),
        STACK_PAGES,
        VmaFlags::READ | VmaFlags::WRITE | VmaFlags::GROWSDOWN,
    ))
    .expect("the test's records do not overlap");
    m
}

/// The stack record of `m` as `find_stack_vma` hands it out for a fault
/// `pages_below` pages under the stack, and the new start that follows.
fn stack_of(m: &VmaManager, pages_below: usize) -> (Vma, usize) {
    let new_start = stack_start() - pages_below * PAGE_SIZE;
    let (start, vma) = m
        .find_stack_vma(VirtAddr::new(new_start))
        .expect("a GROWSDOWN record is above the fault");
    assert_eq!(start.as_usize(), stack_start());
    (*vma, new_start)
}

fn allowed(m: &VmaManager, pages_below: usize, min_addr: usize, max_size: u64) -> Option<bool> {
    let (stack, new_start) = stack_of(m, pages_below);
    Some(m.stack_growth_refusal(&stack, new_start, min_addr, max_size).is_none())
}

fn check(name: &str, got: Option<bool>, want: Option<bool>) {
    if got == want {
        test_pass(name);
    } else {
        test_fail(name, "the growth rule answered differently");
    }
}

/// The refusal of a growth, as a word for the report.
fn refusal(m: &VmaManager, pages_below: usize, min_addr: usize, max_size: u64) -> &'static str {
    let (stack, new_start) = stack_of(m, pages_below);
    match m.stack_growth_refusal(&stack, new_start, min_addr, max_size) {
        None => "none",
        Some(StackGrowthRefusal::BelowMinAddr) => "below the lowest mappable address",
        Some(StackGrowthRefusal::TooLong) => "over RLIMIT_STACK",
        Some(StackGrowthRefusal::GuardGap) => "inside the guard gap",
    }
}

pub fn test_stack_growth_rules() {
    test_group_start(GROUP);

    let readable = VmaFlags::READ | VmaFlags::WRITE;
    let m = tree(Some(readable));
    let stack_len = (STACK_PAGES as u64) * (PAGE_SIZE as u64);
    let gap_pages = STACK_GUARD_GAP / PAGE_SIZE;

    // The mmap18 shapes. A thread stack over a hole of 256 pages grows
    // down to one page above the hole's bottom: allowed. With a page
    // mapped at that bottom, the next page of growth is refused.
    check("mm: a stack grows over its reserved hole", allowed(&m, 1, MIN_ADDR, NO_LIMIT), Some(true));
    check(
        "mm: a stack grows down to the guard gap's edge",
        allowed(&m, HOLE - gap_pages, MIN_ADDR, NO_LIMIT),
        Some(true),
    );
    check(
        "mm: a stack does not grow into the guard gap",
        allowed(&m, HOLE - gap_pages + 1, MIN_ADDR, NO_LIMIT),
        Some(false),
    );

    // The limit is the length of the grown mapping, not an address.
    check(
        "mm: a stack grows up to RLIMIT_STACK",
        allowed(&m, 1, MIN_ADDR, stack_len + PAGE_SIZE as u64),
        Some(true),
    );
    check("mm: a stack stops at RLIMIT_STACK", allowed(&m, 1, MIN_ADDR, stack_len), Some(false));

    // The lowest mappable address: a new start below it is refused, one
    // on it is not refused by that rule.
    let (stack, low) = stack_of(&m, 1);
    let below_min = m.stack_growth_refusal(&stack, MIN_ADDR - PAGE_SIZE, MIN_ADDR, NO_LIMIT);
    let at_min = m.stack_growth_refusal(&stack, MIN_ADDR, MIN_ADDR, NO_LIMIT);
    if below_min == Some(StackGrowthRefusal::BelowMinAddr)
        && at_min != Some(StackGrowthRefusal::BelowMinAddr)
    {
        test_pass("mm: a stack does not grow below the lowest mappable address");
    } else {
        test_fail(GROUP, "the lowest mappable address rule answered differently");
    }

    // A mapping below that grows down too, or that cannot be accessed,
    // has no guard gap: the stack grows up to its end.
    check(
        "mm: no guard gap below a mapping that grows down",
        allowed(&tree(Some(readable | VmaFlags::GROWSDOWN)), HOLE, MIN_ADDR, NO_LIMIT),
        Some(true),
    );
    check(
        "mm: no guard gap below a PROT_NONE mapping",
        allowed(&tree(Some(0)), HOLE, MIN_ADDR, NO_LIMIT),
        Some(true),
    );

    // A fault inside a plain mapping that sits right under the stack is
    // not a growth of the stack (the lookup hands out the stack for it).
    let mut adjacent = VmaManager::new();
    adjacent
        .add(anonymous(stack_start() - BELOW * PAGE_SIZE, BELOW, readable))
        .expect("the test's records do not overlap");
    adjacent
        .add(anonymous(
            stack_start(),
            STACK_PAGES,
            VmaFlags::READ | VmaFlags::WRITE | VmaFlags::GROWSDOWN,
        ))
        .expect("the test's records do not overlap");
    let inside = adjacent.find_stack_vma(VirtAddr::new(stack_start() - PAGE_SIZE));
    let (rec, new_start) = match inside {
        Some((start, vma)) if start.as_usize() == stack_start() => (*vma, stack_start() - PAGE_SIZE),
        _ => {
            test_fail(GROUP, "the lookup did not hand out the stack for a fault inside its neighbor");
            return;
        }
    };
    match adjacent.stack_growth_refusal(&rec, new_start, MIN_ADDR, NO_LIMIT) {
        Some(StackGrowthRefusal::GuardGap) => {
            test_pass("mm: a fault inside the mapping below the stack is not a growth");
        }
        _ => test_fail(GROUP, "a growth into the mapping below the stack was allowed"),
    }

    // Each rule names its refusal.
    let words = [
        refusal(&m, 1, MIN_ADDR, stack_len - 1),
        refusal(&m, HOLE, MIN_ADDR, NO_LIMIT),
        refusal(&m, 1, stack_start(), NO_LIMIT),
        refusal(&m, 1, MIN_ADDR, NO_LIMIT),
    ];
    let want = [
        "over RLIMIT_STACK",
        "inside the guard gap",
        "below the lowest mappable address",
        "none",
    ];
    if words == want {
        test_pass("mm: each rule names its refusal");
    } else {
        test_fail(GROUP, "a refusal is named differently");
    }

    // A fault with no growing mapping above it has nothing to grow.
    let mut plain = VmaManager::new();
    plain
        .add(anonymous(stack_start(), STACK_PAGES, readable))
        .expect("one record");
    if plain.find_stack_vma(VirtAddr::new(stack_start() - PAGE_SIZE)).is_none() {
        test_pass("mm: a fault below a plain mapping finds nothing to grow");
    } else {
        test_fail(GROUP, "a plain mapping was handed out as one that grows");
    }

    // The rule asked with the table a new task starts from: the default
    // RLIMIT_STACK lets the stack grow to that length and not one page
    // past it.
    let soft = default_rlimits()[rlimit_res::STACK].0;
    let alone = tree(None);
    let (rec, _) = stack_of(&alone, 1);
    let to_limit = alone
        .stack_growth_refusal(&rec, stack_end() - soft as usize, MIN_ADDR, soft)
        .is_none();
    let past_limit = alone.stack_growth_refusal(
        &rec,
        stack_end() - soft as usize - PAGE_SIZE,
        MIN_ADDR,
        soft,
    ) == Some(StackGrowthRefusal::TooLong);
    if to_limit && past_limit {
        test_pass("mm: a fresh task's default RLIMIT_STACK lets its stack grow and bounds it");
    } else {
        test_fail(GROUP, "the default RLIMIT_STACK table drove the rule differently");
    }
}
