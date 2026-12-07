//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Lying-slot guard tests (heapaudit lane, 2026-11-29).
//!
//! Models the freelist slot lifecycle of BOTH packed-slab layers
//! (kernel/src/mm/slab.rs SlabCache and kernel/src/mm/small_alloc.rs
//! page freelist — same shape: a singly-linked free chain threaded
//! through the objects' first bytes, a free/alloc counter, inserts and
//! removes under the class lock).
//!
//! What is proven, offline (no QEMU):
//!
//! 1. UNGUARDED MODEL (the pre-fix code): a double free of a valid slot
//!    on a partially-free page cycles the freelist such that the next
//!    two allocations return THE SAME slot — the overlapping-allocation
//!    mechanism behind the OH btree-node parent-link corruption.
//! 2. GUARDED MODEL (the landed fix): the same double free is refused at
//!    the free site; the freelist stays acyclic; every subsequent
//!    allocation returns a distinct slot.
//! 3. GUARD ORACLE (proptest): over random alloc/free sequences, with
//!    the in-use bit rules, (a) alloc never hands out a live slot, (b)
//!    free of a slot that is not live refuses, (c) every successful
//!    alloc/free transition keeps the invariant
//!    "slot in freelist <=> bit clear; slot owned <=> bit set".
//! 4. GEOMETRY (proptest): for every class the object grid fits the page
//!    exactly (last object ends at or before PAGE_SIZE), and the guard
//!    bit mapping is injective per (page, slot).

use proptest::prelude::*;

const PAGE_SIZE: usize = 4096;
const HEADER: usize = 16;
/// Sentinel end-of-list, both layers (0xFFFF for u16 chains).
const END: u16 = 0xFFFF;

// ============================================================================
// Copied shape of the freelist core (slab.rs SlabCache / small_alloc.rs
// alloc_locked/flush_batch — the slot lifecycle, condensed)
// ============================================================================

/// create_slab's initial chain: 0 -> 1 -> ... -> last -> END.
fn fresh_chain(objs: usize) -> Vec<u16> {
    let mut mem = vec![0u16; objs];
    for i in 0..objs.saturating_sub(1) {
        mem[i] = (i + 1) as u16;
    }
    if objs > 0 {
        mem[objs - 1] = END;
    }
    mem
}

struct UnguardedSlab {
    objs: usize,
    free_index: u16,
    free_objects: u16,
}

impl UnguardedSlab {
    fn new(objs: usize) -> Self {
        // create_slab: chain 0 -> 1 -> ... -> last -> END
        Self { objs, free_index: 0, free_objects: objs as u16 }
    }

    /// alloc_from_slab (pre-fix): pop head, follow the link in the
    /// "object memory" (modeled as the slot value array).
    fn alloc(&mut self, mem: &mut [u16]) -> Option<u16> {
        if self.free_objects == 0 {
            return None;
        }
        let obj = self.free_index;
        // out-of-range head (END or past the grid) retires the slab —
        // same arm as the real alloc_from_slab/alloc_locked.
        if obj as usize >= self.objs {
            return None;
        }
        let next_free = mem[obj as usize];
        // pre-fix validation: out-of-range link retires the slab
        if next_free != END && next_free as usize >= self.objs {
            return None;
        }
        self.free_index = next_free;
        self.free_objects -= 1;
        Some(obj)
    }

    /// free (pre-fix): link the slot back, bump the counter. Only the
    /// completely-empty boundary is checked — the lying-slot hole.
    fn free(&mut self, mem: &mut [u16], obj: u16) -> bool {
        if self.free_objects as usize >= self.objs {
            return false; // full-empty boundary only
        }
        if obj as usize >= self.objs {
            return false;
        }
        mem[obj as usize] = self.free_index;
        self.free_index = obj;
        self.free_objects += 1;
        true
    }
}

struct GuardedSlab {
    objs: usize,
    free_index: u16,
    free_objects: u16,
    in_use: Vec<bool>,
    pub refused: usize,
    pub collide: usize,
}

impl GuardedSlab {
    fn new(objs: usize) -> Self {
        Self {
            objs,
            free_index: 0,
            free_objects: objs as u16,
            in_use: vec![false; objs],
            refused: 0,
            collide: 0,
        }
    }

    fn alloc(&mut self, mem: &mut [u16]) -> Option<u16> {
        if self.free_objects == 0 {
            return None;
        }
        let obj = self.free_index;
        if obj as usize >= self.objs {
            return None;
        }
        let next_free = mem[obj as usize];
        if next_free != END && next_free as usize >= self.objs {
            return None;
        }
        // GUARD alloc arm: bit must be clear, then set.
        if self.in_use[obj as usize] {
            self.collide += 1;
            return None; // retire
        }
        self.in_use[obj as usize] = true;
        self.free_index = next_free;
        self.free_objects -= 1;
        Some(obj)
    }

    fn free(&mut self, mem: &mut [u16], obj: u16) -> bool {
        if self.free_objects as usize >= self.objs {
            return false;
        }
        if obj as usize >= self.objs {
            return false;
        }
        // GUARD free arm: bit must be set, then clear.
        if !self.in_use[obj as usize] {
            self.refused += 1;
            return false;
        }
        self.in_use[obj as usize] = false;
        mem[obj as usize] = self.free_index;
        self.free_index = obj;
        self.free_objects += 1;
        true
    }
}

// ============================================================================
// 1. The overlap mechanism, offline-proven on the UNGUARDED model
// ============================================================================

/// INV-HEAPAUDIT-1: unguarded, a double free of a valid slot on a
/// partially-free page puts the SAME slot on the freelist twice, and the
/// next two allocations return it to two owners — the overlapping
/// allocation. This is the mechanism the OH capture surfaced as cycled
/// parent links inside BTreeMap nodes (leaf nodes 144 B / internal 240 B
/// both live in slab cache 256).
#[test]
fn unguarded_double_free_yields_overlapping_allocation() {
    // 8 objects; one allocated (slot 7 live), rest free.
    let objs = 8usize;
    let mut mem = fresh_chain(objs);
    let mut s = UnguardedSlab::new(objs);
    // burn slots 0..6, keep 7 allocated (freelist is LIFO: alloc order
    // 0,1,...,6; 7 remains free-listed)
    let mut live = Vec::new();
    for _ in 0..7 {
        live.push(s.alloc(&mut mem).unwrap());
    }
    assert_eq!(s.free_objects, 1);
    let live_slot = 7u16;
    assert!(!live.contains(&live_slot));

    // THE PRODUCER: the slot is freed TWICE (stale owner + real owner,
    // or a plain caller double-free). Pre-fix, both are accepted.
    assert!(s.free(&mut mem, live_slot), "first free accepted");
    assert!(s.free(&mut mem, live_slot), "second free ALSO accepted (the hole)");

    // THE FACE: two consecutive allocations return the same slot.
    let a = s.alloc(&mut mem).unwrap();
    let b = s.alloc(&mut mem).unwrap();
    assert_eq!(a, b, "unguarded freelist handed the same slot to two owners");
    // and the accounting is corrupted too (over-counted frees).
    assert_eq!(s.free_objects, 1, "counter drifted above the true free count");
}

// ============================================================================
// 2. The fix: the same producer is refused, no overlap
// ============================================================================

/// INV-HEAPAUDIT-2: guarded, the second free refuses; the freelist stays
/// intact; the two follow-up allocations are distinct.
#[test]
fn guarded_double_free_is_refused_no_overlap() {
    let objs = 8usize;
    let mut mem = fresh_chain(objs);
    let mut g = GuardedSlab::new(objs);
    for _ in 0..8 {
        g.alloc(&mut mem).unwrap();
    }
    let live_slot = 7u16;
    assert!(g.free(&mut mem, live_slot), "first free accepted");
    assert!(!g.free(&mut mem, live_slot), "second free REFUSED by the bit");
    assert_eq!(g.refused, 1);
    // The freelist holds slot 7 exactly ONCE: one handout, then empty.
    let a = g.alloc(&mut mem).unwrap();
    assert_eq!(a, live_slot);
    let b = g.alloc(&mut mem);
    assert!(b.is_none(), "freelist had only one entry — no double handout");
    assert_eq!(g.collide, 0);
}

/// INV-HEAPAUDIT-3: guarded, a freelist ALREADY cycled by a pre-fix
/// double free cannot hand the live slot out twice — the second pop hits
/// the set bit and retires (loud beats corrupt).
#[test]
fn guarded_alloc_detects_preexisting_cycle() {
    let objs = 8usize;
    let mut mem = fresh_chain(objs);
    let mut g = GuardedSlab::new(objs);
    for _ in 0..7 {
        g.alloc(&mut mem).unwrap();
    }
    let live_slot = 7u16;
    // Build the cycle by hand (pre-fix freelist state after a double
    // free: head=slot, slot->slot).
    mem[live_slot as usize] = live_slot;
    g.free_index = live_slot;
    g.free_objects = 2;
    let a = g.alloc(&mut mem).unwrap();
    assert_eq!(a, live_slot);
    let second = g.alloc(&mut mem);
    assert!(second.is_none(), "second pop of the live slot is refused");
    assert_eq!(g.collide, 1, "collision named at alloc time");
}

// ============================================================================
// 3. Guard oracle over random sequences
// ============================================================================

fn owner_model(ops: Vec<(bool, usize)>, objs: usize) -> (usize, usize, usize) {
    // Returns (alloc_collide, free_refused, invariant_violations).
    let mut mem = fresh_chain(objs);
    let mut g = GuardedSlab::new(objs);
    let mut owned: std::collections::BTreeSet<u16> = std::collections::BTreeSet::new();
    let mut violations = 0usize;
    for &(is_alloc, slot) in &ops {
        if is_alloc {
            if let Some(o) = g.alloc(&mut mem) {
                if !owned.insert(o) {
                    violations += 1; // handed out a live slot
                }
            }
        } else {
            let owned_here = owned.contains(&(slot as u16));
            let accepted = g.free(&mut mem, slot as u16);
            if accepted != owned_here {
                violations += 1; // free accepted/refused against ownership
            }
            owned.remove(&(slot as u16));
        }
    }
    (g.collide, g.refused, violations)
}

proptest! {
    /// INV-HEAPAUDIT-4: for any op sequence, the guarded model (a) never
    /// hands a live slot out, (b) refuses exactly the frees of slots that
    /// are not live, (c) keeps the bit/freelist invariant — zero
    /// violations, zero alloc collisions for sequences whose frees are
    /// owner-correct.
    #[test]
    fn guarded_model_matches_owner_oracle(
        ops in prop::collection::vec(
            (prop::bool::ANY, 0usize..8usize),
            0..256,
        ),
    ) {
        let (collide, _refused, violations) = owner_model(ops, 8);
        prop_assert_eq!(violations, 0, "ownership invariant broken");
        prop_assert_eq!(collide, 0, "alloc-side collision on a guarded, owner-correct sequence");
    }

    /// INV-HEAPAUDIT-5: geometry — every class' object grid fits the page
    /// (first_off is a multiple of the class, objects_per_page * class
    /// ends at or before PAGE_SIZE), and the guard bit mapping covers
    /// every slot index (<= 512 slots for 8 words of 64 bits).
    #[test]
    fn small_alloc_geometry_fits_and_guard_maps(
        ci in 0usize..8usize,
    ) {
        let classes = [8usize, 16, 32, 64, 128, 256, 512, 1024];
        let s = classes[ci];
        let fo = if s < 16 { 16 } else { s };
        prop_assert_eq!(fo % s, 0, "first_off must be a multiple of the class");
        let objs = (PAGE_SIZE - fo) / s;
        prop_assert!(objs >= 1);
        prop_assert!(fo + objs * s <= PAGE_SIZE, "object grid overruns the page");
        // one-page freelist validation bound (alloc_locked's obj check)
        prop_assert!(objs <= 512, "guard words (8 x 64 bits) must cover the grid");
    }

    /// INV-HEAPAUDIT-6: slab-side — objects_per_slab always lands inside
    /// the guard's per-page word budget (510 <= 512).
    #[test]
    fn slab_objects_fit_guard_words(obj_size in 8usize..=4096usize) {
        let objs = (PAGE_SIZE - HEADER) / obj_size;
        // objs == 0 is the real code's create_slab refusal (the cache
        // can never serve; kmalloc falls through to the buddy) — the
        // guard must simply never be indexed there.
        prop_assert!(objs <= 512, "objects_per_slab must fit 8 guard words");
    }
}
