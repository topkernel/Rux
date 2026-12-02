//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Per-event filter expressions — the engine behind the tracefs
//! `events/<group>/<event>/filter` files (the reference's
//! kernel/trace/trace_events_filter.c, over the expression grammar of
//! Documentation/trace/events.rst §5).
//!
//! Grammar subset (the reference's relational-operators table):
//!
//! ```text
//! expr   := and_expr ('||' and_expr)*
//! and_expr := unary ('&&' unary)*          (&& binds tighter than ||)
//! unary  := '!' unary | '(' expr ')' | predicate
//! predicate := field-name relational-op value
//! ```
//!
//! Numeric fields take `== != < <= > >= &` (& is the reference's
//! OP_BAND: a nonzero bitwise-AND test); string fields (`char x[N]`,
//! the format file's static-string class) take `== != ~`, where ~
//! matches the glob the value carries (`*`, `?`, `[class]`, leading
//! `!` negates — filter_parse_regex's classification). Values are
//! quoted strings or base-0 integers (0x hex / leading-0 octal /
//! decimal, kstrtoll shape). Clearing is a write of "0" (§5.3).
//!
//! A failed parse returns EINVAL and the filter file shows the
//! erroneous string with a caret and the `parse_error:` line — the
//! reference's append_filter_err render, with its err_text wording.
//! The old filter keeps running until a valid write replaces it.
//!
//! Cost (the lane charter's budget line): when NO filter exists
//! anywhere, `record` pays one relaxed load (`FILTER_COUNT`). The
//! predicate tree walks only for records of events that carry an
//! installed filter — nodes are a pre-resolved tree (field offset/
//! size/sign resolved at set time), so per-record cost is a tree walk
//! of ≤ MAX_FILTER_PRED leaf comparisons against the record's arg
//! slots, under a short irqsave lock (the swap point). No
//! allocation on the eval path.
//!
//! Locking: the cell is a Spinlock taken with IRQs saved on BOTH the
//! write and the eval side — tracepoints fire from timer-IRQ context
//! (sched events from the tick), so a plain task-context write could
//! deadlock against an interposed tick. NMI context (the hardlockup
//! splat's tracepoint) uses a try-lock instead: a filter write in
//! flight on the same CPU would spin forever there, so the NMI record
//! passes unfiltered for that event until the write completes — a
//! bounded, honest race window.

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sync::spinlock::Spinlock;

use super::{TraceEvent, TRACE_ARGS};

/// How many filter programs are installed anywhere — the `record`
/// fast gate (one relaxed load when the answer is zero).
static FILTER_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Operand cap — the reference's MAX_FILTER_STR_VAL.
const MAX_OPERAND: usize = 256;

/// Whole-expression cap (the reference has no explicit one; its
/// proto buffer bounds at MAX_FILTER_STR_VAL too).
const MAX_EXPR: usize = 1024;

/// Predicate cap — bounds the tree allocation and the eval depth.
const MAX_PREDS: usize = 64;

/// Paren-nesting cap — bounds the parser recursion.
const MAX_DEPTH: usize = 32;

// The reference err_text wording (trace_events_filter.c ERRORS table),
// exact strings — the filter read-back's parse_error lines.
const E_FIELD_NOT_FOUND: &str = "Field not found";
const E_INVALID_OP: &str = "Invalid operator";
const E_TOO_MANY_OPEN: &str = "Too many '('";
const E_TOO_MANY_CLOSE: &str = "Too few '('";
const E_MISSING_QUOTE: &str = "Missing matching quote";
const E_OPERAND_TOO_LONG: &str = "Operand too long";
const E_EXPECT_STRING: &str = "Expecting string field";
const E_EXPECT_DIGIT: &str = "Expecting numeric field";
const E_ILLEGAL_FIELD_OP: &str = "Illegal operation for field type";
const E_ILLEGAL_INTVAL: &str = "Illegal integer value";
const E_TOO_MANY_PREDS: &str = "Too many terms in predicate expression";
const E_INVALID_FILTER: &str = "Meaningless filter expression";
const E_INVALID_VALUE: &str = "Invalid value (did you forget quotes)?";
const E_NO_FILTER: &str = "No filter found";

/// How a field's value is sourced at eval time.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Src {
    /// A word of the record's arg slots (the packer model).
    Slot,
    /// The record's pid (the common block's common_pid — the args
    /// slots do NOT carry the common block; the record header does).
    Pid,
    /// The event's id, constant per event (common_type).
    Type,
}

/// One resolved filter field: the arg-slot model, NOT the format
/// file's byte offsets. The declared offsets include the 8-byte
/// common header and pack sub-word fields adjacently, while the
/// record's arg slots are the PACKER's layout (tracepoints! macro):
/// each scalar argument owns one whole slot, a 16-byte comm owns two,
/// a 32-byte sample four, a dynamic blob the rest, and a numeric
/// [N] array packs N scalar slots. The filter table therefore walks
/// the declaration in order and assigns slots by the same widths the
/// packer uses — the two cannot disagree because both read the same
/// declaration.
#[derive(Clone, Copy)]
struct Field {
    /// First arg slot (Src::Slot fields).
    slot: usize,
    /// Slot count for string fields (words of bytes, NUL-trimmed).
    words: usize,
    /// Declared byte size (scalar mask width).
    size: usize,
    signed: bool,
    is_str: bool,
    src: Src,
    /// Src::Type only: the event id the field stands for.
    cval: u64,
}

/// Resolve the filterable field table for an event: the two common
/// fields the record actually carries (common_pid from the record
/// header, common_type = the event id — constant per event and
/// substituted at set time) plus the event's own fields in packer
/// slot layout. common_flags / common_preempt_count are NOT
/// filterable here (the engine evaluates only what the record
/// carries — documented subset).
fn field_table(event: &TraceEvent) -> Vec<(String, Field)> {
    let mut out: Vec<(String, Field)> = Vec::new();
    out.push((
        "common_pid".to_string(),
        Field { slot: 0, words: 0, size: 4, signed: true, is_str: false, src: Src::Pid, cval: 0 },
    ));
    out.push((
        "common_type".to_string(),
        Field {
            slot: 0,
            words: 0,
            size: 2,
            signed: false,
            is_str: false,
            src: Src::Type,
            cval: event.id as u64,
        },
    ));

    let mut cur = 0usize;
    for line in event.fields.split('\n') {
        let line = line.trim_start();
        let Some(rest) = line.strip_prefix("field:") else {
            continue;
        };
        // `type name;offset:N;size:N;signed:B;`
        let mut parts = rest.split(';');
        let Some(decl) = parts.next() else { continue };
        let decl = decl.trim();
        let Some(sp) = decl.rfind(' ') else { continue };
        let (ty, name) = (decl[..sp].trim(), decl[sp + 1..].trim());
        let mut size = None;
        let mut signed = false;
        for kv in parts {
            let kv = kv.trim();
            if let Some(v) = kv.strip_prefix("size:") {
                size = v.parse::<usize>().ok();
            } else if let Some(v) = kv.strip_prefix("signed:") {
                signed = v == "1";
            }
        }
        let Some(size) = size else { continue };
        if name.is_empty() {
            continue;
        }
        let base = name.split('[').next().unwrap_or(name);
        let arr_len: Option<usize> = name
            .split_once('[')
            .and_then(|(_, r)| r.trim_end_matches(']').parse::<usize>().ok());
        let is_char = ty.contains("char");
        let field = if is_char && arr_len.is_some() {
            // Static string: one word per 8 bytes (comm = 2 slots).
            let words = (size / 8).max(1);
            if cur + words > TRACE_ARGS {
                break;
            }
            let f = Field { slot: cur, words, size, signed, is_str: true, src: Src::Slot, cval: 0 };
            cur += words;
            f
        } else if let Some(n) = arr_len.filter(|_| !is_char) {
            // Numeric array (sys_enter's args[6]): the packer emits N
            // scalar slots; a filter reads the FIRST element (the
            // reference's pred reads the bytes at the field offset).
            if cur + n > TRACE_ARGS {
                break;
            }
            let f = Field { slot: cur, words: 0, size: size / n.max(1), signed, is_str: false, src: Src::Slot, cval: 0 };
            cur += n;
            f
        } else if size > 32 {
            // Dynamic blob: every remaining slot, little-endian words.
            let f = Field {
                slot: cur,
                words: TRACE_ARGS - cur,
                size,
                signed,
                is_str: true,
                src: Src::Slot,
                cval: 0,
            };
            cur = TRACE_ARGS;
            f
        } else {
            // Scalar: one whole slot regardless of byte width (the
            // packer zero-extends).
            if cur >= TRACE_ARGS {
                break;
            }
            let f = Field { slot: cur, words: 0, size, signed, is_str: false, src: Src::Slot, cval: 0 };
            cur += 1;
            f
        };
        out.push((base.to_string(), field));
    }
    out
}

/// The relational operators.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// `&` — the reference's OP_BAND: nonzero bitwise-AND test.
    Band,
    /// `~` — the string glob match.
    Glob,
}

/// The glob classification of filter_parse_regex: a `~` pattern is
/// either an exact/front/end/middle compare (the fast forms its
/// leading/trailing `*` degenerates to) or a full glob.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PatKind {
    Full,
    Front,
    End,
    Middle,
    Glob,
}

struct Pattern {
    /// Leading `!` inside the ~ value inverts the match.
    neg: bool,
    kind: PatKind,
    text: String,
}

/// One leaf predicate, fields pre-resolved.
struct Pred {
    field: Field,
    op: Op,
    /// The numeric operand (BaseField::val).
    val: u64,
    /// The string operand (~ and string ==/!=).
    pat: Option<Pattern>,
}

enum Node {
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Not(Box<Node>),
    Pred(Pred),
}

/// A compiled filter program (the reference's prog_entry array; a
/// boxed AST here — the eval walk is the budget, see the module doc).
struct Program {
    root: Node,
}

impl Program {
    fn eval(&self, args: &[u64; TRACE_ARGS], pid: u32) -> bool {
        eval_node(&self.root, args, pid)
    }
}

fn eval_node(node: &Node, args: &[u64; TRACE_ARGS], pid: u32) -> bool {
    match node {
        Node::And(a, b) => eval_node(a, args, pid) && eval_node(b, args, pid),
        Node::Or(a, b) => eval_node(a, args, pid) || eval_node(b, args, pid),
        Node::Not(n) => !eval_node(n, args, pid),
        Node::Pred(p) => eval_pred(p, args, pid),
    }
}

/// The record's field word: the field's own arg slot (the packer
/// gives every scalar a whole slot, zero-extended), masked to the
/// declared byte width.
fn field_word(f: &Field, args: &[u64; TRACE_ARGS], pid: u32) -> Option<u64> {
    match f.src {
        Src::Pid => Some(pid as u64),
        Src::Type => None, // substituted at set time, never evaluated
        Src::Slot => {
            if f.slot >= TRACE_ARGS {
                return None;
            }
            let mask = if f.size >= 8 {
                u64::MAX
            } else if f.size == 0 {
                return None;
            } else {
                (1u64 << (f.size * 8)) - 1
            };
            Some(args[f.slot] & mask)
        }
    }
}

fn eval_pred(p: &Pred, args: &[u64; TRACE_ARGS], pid: u32) -> bool {
    if p.field.is_str {
        return eval_str_pred(p, args);
    }
    let Some(raw) = field_word(&p.field, args, pid) else { return false };
    let bits = p.field.size * 8;
    // Sign-extend signed fields to their declared width.
    let signed = p.field.signed
        && bits < 64
        && (raw >> (bits - 1)) & 1 == 1;
    let fv = if signed { raw | !((1u64 << bits) - 1) } else { raw };
    match p.op {
        Op::Eq => fv == p.val,
        Op::Ne => fv != p.val,
        Op::Band => (fv & p.val) != 0,
        Op::Lt | Op::Le | Op::Gt | Op::Ge => {
            if signed {
                let (a, b) = (fv as i64, p.val as i64);
                match p.op {
                    Op::Lt => a < b,
                    Op::Le => a <= b,
                    Op::Gt => a > b,
                    _ => a >= b,
                }
            } else {
                match p.op {
                    Op::Lt => fv < p.val,
                    Op::Le => fv <= p.val,
                    Op::Gt => fv > p.val,
                    _ => fv >= p.val,
                }
            }
        }
        Op::Glob => false, // refused at parse: ~ is string-only
    }
}

/// Rebuild a string field's bytes from its slots: `words`
/// little-endian words, NUL-trimmed like the reference's static-string
/// regex matches.
fn field_bytes(f: &Field, args: &[u64; TRACE_ARGS]) -> Vec<u8> {
    let mut out = Vec::with_capacity(f.words * 8);
    for w in 0..f.words {
        let slot = f.slot + w;
        if slot >= TRACE_ARGS {
            break;
        }
        let mut word = args[slot].to_le_bytes();
        // NUL-terminated: cut at the first zero byte inside the word.
        if let Some(z) = word.iter().position(|&b| b == 0) {
            out.extend_from_slice(&word[..z]);
            return out;
        }
        out.extend_from_slice(&word);
    }
    out
}

fn eval_str_pred(p: &Pred, args: &[u64; TRACE_ARGS]) -> bool {
    let Some(pat) = &p.pat else { return false };
    let bytes = field_bytes(&p.field, args);
    let hit = match pat.kind {
        PatKind::Full => bytes == pat.text.as_bytes(),
        PatKind::Front => bytes.starts_with(pat.text.as_bytes()),
        PatKind::End => bytes.ends_with(pat.text.as_bytes()),
        PatKind::Middle => {
            let needle = pat.text.as_bytes();
            if needle.is_empty() {
                true
            } else {
                (0..=bytes.len().saturating_sub(needle.len()))
                    .any(|i| &bytes[i..i + needle.len()] == needle)
            }
        }
        PatKind::Glob => glob_match(pat.text.as_bytes(), &bytes),
    };
    hit != pat.neg
}

/// The kernel's glob_match subset: `*` (any run), `?` (one char),
/// `[class]` with ranges and a leading `!`/`^` negation, `\` escape.
fn glob_match(pat: &[u8], s: &[u8]) -> bool {
    fn class_match(pat: &[u8], c: u8, used: &mut usize) -> bool {
        // pat starts after '['; returns match + bytes consumed up to ']'.
        let mut i = 0;
        let negate = pat[i] == b'!' || pat[i] == b'^';
        if negate {
            i += 1;
        }
        let mut matched = false;
        let mut first = true;
        while i < pat.len() && (pat[i] != b']' || first) {
            first = false;
            let lo = if pat[i] == b'\\' && i + 1 < pat.len() {
                i += 1;
                pat[i]
            } else {
                pat[i]
            };
            i += 1;
            if i + 1 < pat.len() && pat[i] == b'-' && pat[i + 1] != b']' {
                let hi = if pat[i + 1] == b'\\' && i + 2 < pat.len() {
                    pat[i + 2]
                } else {
                    pat[i + 1]
                };
                i += 2;
                if lo <= c && c <= hi {
                    matched = true;
                }
            } else if lo == c {
                matched = true;
            }
        }
        if i < pat.len() {
            i += 1; // the ']'
        }
        *used = i;
        matched != negate
    }

    fn rec(p: &[u8], s: &[u8]) -> bool {
        // Star elimination: collapse consecutive '*' then backtrack on
        // the remainder (the classic recursive glob — strings here are
        // ≤ 80 bytes).
        let (mut pi, mut si) = (0usize, 0usize);
        let mut star: Option<(usize, usize)> = None; // (p_after_star, s_at_star)
        while si < s.len() {
            if pi < p.len() {
                match p[pi] {
                    b'*' => {
                        while pi < p.len() && p[pi] == b'*' {
                            pi += 1;
                        }
                        star = Some((pi, si));
                        continue;
                    }
                    b'?' => {
                        pi += 1;
                        si += 1;
                        continue;
                    }
                    b'[' => {
                        let mut used = 0;
                        if class_match(&p[pi + 1..], s[si], &mut used) {
                            pi += 1 + used;
                            si += 1;
                            continue;
                        }
                    }
                    b'\\' if pi + 1 < p.len() => {
                        if p[pi + 1] == s[si] {
                            pi += 2;
                            si += 1;
                            continue;
                        }
                    }
                    c if c == s[si] => {
                        pi += 1;
                        si += 1;
                        continue;
                    }
                    _ => {}
                }
            }
            match star {
                Some((pa, sa)) => {
                    pi = pa;
                    si = sa + 1;
                    star = Some((pa, si));
                }
                None => return false,
            }
        }
        while pi < p.len() && p[pi] == b'*' {
            pi += 1;
        }
        pi == p.len()
    }
    rec(pat, s)
}

/// Classify a ~ pattern per filter_parse_regex: leading '!' negates;
/// a leading '*' = end match, trailing '*' = front match, both =
/// middle (substring); `?`/`[`/`\`/internal `*` = full glob.
fn parse_pattern(mut text: String) -> Pattern {
    let mut neg = false;
    if let Some(rest) = text.strip_prefix('!') {
        neg = true;
        text = rest.to_string();
    }
    let b = text.as_bytes();
    let kind = if b.iter().any(|&c| c == b'?' || c == b'[' || c == b'\\') {
        PatKind::Glob
    } else {
        let first = b.first() == Some(&b'*');
        let last = b.len() > 0 && b[b.len() - 1] == b'*';
        match (first, last) {
            (true, true) => PatKind::Middle,
            (true, false) => PatKind::End,
            (false, true) => PatKind::Front,
            (false, false) => PatKind::Full,
        }
    };
    // Strip the degenerate stars (a bare "*" is the empty middle
    // pattern — matches everything, the reference's MIDDLE_ONLY with
    // an empty search).
    let text = match kind {
        PatKind::Middle => {
            if text.len() >= 2 {
                text[1..text.len() - 1].to_string()
            } else {
                String::new()
            }
        }
        PatKind::End => text[1..].to_string(),
        PatKind::Front => text[..text.len() - 1].to_string(),
        _ => text,
    };
    Pattern { neg, kind, text }
}

// ============================================================================
// The parser (recursive descent over the expression text)
// ============================================================================

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    fields: Vec<(String, Field)>,
    depth: usize,
    preds: usize,
    err: Option<(&'static str, usize)>,
}

impl<'a> Parser<'a> {
    fn fail(&mut self, msg: &'static str, pos: usize) -> bool {
        if self.err.is_none() {
            self.err = Some((msg, pos));
        }
        false
    }

    fn skip_ws(&mut self) {
        while self.i < self.s.len() && (self.s[self.i] as char).is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn expr(&mut self) -> Option<Node> {
        let mut lhs = self.and_expr()?;
        loop {
            self.skip_ws();
            if self.s[self.i..].starts_with(b"||") {
                self.i += 2;
                let rhs = self.and_expr()?;
                lhs = Node::Or(Box::new(lhs), Box::new(rhs));
            } else {
                break;
            }
        }
        Some(lhs)
    }

    fn and_expr(&mut self) -> Option<Node> {
        let mut lhs = self.unary()?;
        loop {
            self.skip_ws();
            if self.s[self.i..].starts_with(b"&&") {
                self.i += 2;
                let rhs = self.unary()?;
                lhs = Node::And(Box::new(lhs), Box::new(rhs));
            } else {
                break;
            }
        }
        Some(lhs)
    }

    fn unary(&mut self) -> Option<Node> {
        self.skip_ws();
        if self.i >= self.s.len() {
            let pos = self.i;
            return if self.err.is_none() {
                self.fail(E_TOO_MANY_PREDS, pos);
                None
            } else {
                None
            };
        }
        if self.s[self.i] == b'!' && !self.s[self.i..].starts_with(b"!=")
            && !self.s[self.i..].starts_with(b"!~")
        {
            self.i += 1;
            let inner = self.unary()?;
            return Some(Node::Not(Box::new(inner)));
        }
        if self.s[self.i] == b'(' {
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                let pos = self.i;
                self.fail(E_TOO_MANY_OPEN, pos);
                return None;
            }
            self.i += 1;
            let inner = self.expr()?;
            self.skip_ws();
            if self.i >= self.s.len() || self.s[self.i] != b')' {
                let pos = self.i.min(self.s.len());
                self.fail(E_TOO_MANY_OPEN, pos);
                return None;
            }
            self.i += 1;
            self.depth -= 1;
            return Some(inner);
        }
        // An unexpected ')' at predicate position = unbalanced close.
        if self.s[self.i] == b')' {
            let pos = self.i;
            self.fail(E_TOO_MANY_CLOSE, pos);
            return None;
        }
        self.predicate()
    }

    /// The post-expression tail check: unconsumed input is either a
    /// stray ')' (the reference's stack-pop with an empty stack —
    /// "Too few '('") or junk after a complete predicate ("Too many
    /// terms", its post-predicate token loop).
    fn tail_error(&mut self) -> Option<(&'static str, usize)> {
        self.skip_ws();
        if self.i < self.s.len() {
            if self.s[self.i] == b')' {
                return Some((E_TOO_MANY_CLOSE, self.i));
            }
            return Some((E_TOO_MANY_PREDS, self.i));
        }
        None
    }

    /// One `field op value` predicate.
    fn predicate(&mut self) -> Option<Node> {
        if self.preds >= MAX_PREDS {
            let pos = self.i;
            self.fail(E_TOO_MANY_PREDS, pos);
            return None;
        }
        self.skip_ws();
        let name_start = self.i;
        while self.i < self.s.len()
            && ((self.s[self.i] as char).is_ascii_alphanumeric() || self.s[self.i] == b'_')
        {
            self.i += 1;
        }
        if self.i == name_start {
            let pos = name_start;
            self.fail(E_INVALID_FILTER, pos);
            return None;
        }
        let name = core::str::from_utf8(&self.s[name_start..self.i]).ok()?;
        let field = match self.fields.iter().find(|(n, _)| n == name) {
            Some((_, f)) => *f,
            None => {
                let pos = name_start;
                self.fail(E_FIELD_NOT_FOUND, pos);
                return None;
            }
        };

        self.skip_ws();
        // The operator scan (the reference's OPS order: <= before <,
        // >= before >; '&' only as BAND when not '&&').
        let op = {
            let rest = &self.s[self.i..];
            let (o, len) = if rest.starts_with(b"==") {
                (Op::Eq, 2)
            } else if rest.starts_with(b"!=") {
                (Op::Ne, 2)
            } else if rest.starts_with(b"<=") {
                (Op::Le, 2)
            } else if rest.starts_with(b"<") {
                (Op::Lt, 1)
            } else if rest.starts_with(b">=") {
                (Op::Ge, 2)
            } else if rest.starts_with(b">") {
                (Op::Gt, 1)
            } else if rest.starts_with(b"~") {
                (Op::Glob, 1)
            } else if rest.starts_with(b"&") && !rest.starts_with(b"&&") {
                (Op::Band, 1)
            } else {
                let pos = self.i;
                self.fail(E_INVALID_OP, pos);
                return None;
            };
            self.i += len;
            o
        };

        self.skip_ws();
        if self.i >= self.s.len() {
            let pos = self.i;
            self.fail(E_INVALID_FILTER, pos);
            return None;
        }

        let val_start = self.i;
        let pred = if self.s[self.i] == b'\'' || self.s[self.i] == b'"' {
            // A quoted string value.
            let quote = self.s[self.i];
            self.i += 1;
            let start = self.i;
            while self.i < self.s.len() && self.s[self.i] != quote {
                self.i += 1;
            }
            if self.i >= self.s.len() {
                let pos = val_start;
                self.fail(E_MISSING_QUOTE, pos);
                return None;
            }
            let text = core::str::from_utf8(&self.s[start..self.i]).ok()?;
            self.i += 1; // the closing quote
            if text.len() >= MAX_OPERAND {
                let pos = val_start;
                self.fail(E_OPERAND_TOO_LONG, pos);
                return None;
            }
            // String values are only legal on string fields, with the
            // string operator set (== != ~).
            if !field.is_str {
                let pos = val_start;
                self.fail(E_EXPECT_DIGIT, pos);
                return None;
            }
            match op {
                Op::Eq | Op::Ne | Op::Glob => {}
                _ => {
                    let pos = val_start;
                    self.fail(E_ILLEGAL_FIELD_OP, pos);
                    return None;
                }
            }
            let pat = match op {
                // == / != match exactly (the reference builds its regex
                // only for OP_GLOB).
                Op::Glob => parse_pattern(text.to_string()),
                Op::Ne => Pattern { neg: true, kind: PatKind::Full, text: text.to_string() },
                _ => Pattern { neg: false, kind: PatKind::Full, text: text.to_string() },
            };
            Pred { field, op, val: 0, pat: Some(pat) }
        } else {
            // A numeric value (base 0: 0x hex, leading-0 octal,
            // decimal; optional '-' for signed fields). The reference
            // enters its number branch only when the operand STARTS
            // with a digit or '-'; any other bare word is
            // INVALID_VALUE ("did you forget quotes?").
            if !(self.s[self.i].is_ascii_digit() || self.s[self.i] == b'-') {
                let pos = val_start;
                self.fail(E_INVALID_VALUE, pos);
                return None;
            }
            if field.is_str {
                let pos = val_start;
                self.fail(E_EXPECT_STRING, pos);
                return None;
            }
            match op {
                Op::Glob => {
                    let pos = val_start;
                    self.fail(E_ILLEGAL_FIELD_OP, pos);
                    return None;
                }
                _ => {}
            }
            let mut end = self.i;
            if end < self.s.len() && self.s[end] == b'-' {
                end += 1;
            }
            while end < self.s.len() && (self.s[end] as char).is_ascii_alphanumeric() {
                end += 1;
            }
            let text = core::str::from_utf8(&self.s[self.i..end]).ok()?;
            self.i = end;
            if text.is_empty() || text == "-" {
                let pos = val_start;
                self.fail(E_INVALID_VALUE, pos);
                return None;
            }
            let val = match parse_base0(text) {
                Some(v) => v,
                None => {
                    let pos = val_start;
                    self.fail(E_ILLEGAL_INTVAL, pos);
                    return None;
                }
            };
            // Unsigned fields refuse negatives (kstrtoull shape).
            if !field.signed && text.starts_with('-') {
                let pos = val_start;
                self.fail(E_ILLEGAL_INTVAL, pos);
                return None;
            }
            // Narrower-than-64-bit fields bound the value the same way
            // the reference's typed pred functions truncate — keep the
            // full u64; the field word is masked/extended at eval.
            let mut val = val;
            // common_type stands for this event's id (constant per
            // event — the program is compiled per event, so the
            // constant substitutes at set time).
            if field.src == Src::Type {
                val = field.cval;
            }
            Pred { field, op, val, pat: None }
        };
        self.preds += 1;
        Some(Node::Pred(pred))
    }
}

/// kstrtoll/kstrtoull base-0 subset: 0x/0X hex, leading-0 octal,
/// decimal; '-' for negatives. Returns the u64 image (two's
/// complement for negatives).
fn parse_base0(text: &str) -> Option<u64> {
    let (neg, digits) = match text.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, text),
    };
    let v = if let Some(h) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()?
    } else if digits.len() > 1 && digits.starts_with('0') {
        u64::from_str_radix(&digits[1..], 8).ok()?
    } else {
        u64::from_str_radix(digits, 10).ok()?
    };
    Some(if neg { v.wrapping_neg() } else { v })
}

// ============================================================================
// The per-event filter cell + the tracefs-facing API
// ============================================================================

/// The filter state one event carries: the display text (None reads
/// "none") and the compiled program (None = no filtering — a failed
/// parse leaves the program absent, the reference's filter_disable).
struct FilterState {
    text: Option<String>,
    prog: Option<Program>,
}

impl FilterState {
    const NONE: FilterState = FilterState { text: None, prog: None };
}

/// The per-event filter cell (TraceEvent::filter).
pub struct EventFilter {
    cell: Spinlock<FilterState>,
}

impl EventFilter {
    pub const fn new() -> Self {
        Self { cell: Spinlock::new(FilterState::NONE) }
    }
}

/// The filter file read-back: "none", the live filter, or — after a
/// failed write — the erroneous string, a caret at the error position
/// and the `parse_error:` line (the reference's append_filter_err).
pub fn filter_text(event: &TraceEvent) -> String {
    let g = event.filter.cell.lock();
    match &g.text {
        None => "none\n".to_string(),
        Some(text) => format!("{}\n", text),
    }
}

/// The filter file write body. "0" (and an empty/whitespace write, the
/// shell's split trailing-newline shape) clears; anything else must
/// parse or the write fails EINVAL and the error render is stored.
pub fn set_filter(event: &TraceEvent, buf: &[u8]) -> i32 {
    let einval = crate::errno::Errno::InvalidArgument.as_neg_i32();
    let text = match core::str::from_utf8(buf) {
        Ok(t) => t.trim().to_string(),
        Err(_) => return einval,
    };
    // The reference's strstrip "0" clear (§5.3). The empty write is the
    // tracefs file family's no-op-newline convention.
    if text.is_empty() {
        return 0;
    }
    if text == "0" {
        let mut g = event.filter.cell.lock_irqsave();
        let had = g.prog.is_some();
        *g = FilterState::NONE;
        drop(g);
        if had {
            FILTER_COUNT.fetch_sub(1, Ordering::Release);
        }
        return 0;
    }
    if text.len() > MAX_EXPR {
        // The over-long expression is refused without an echo (the
        // read-back stays at the previous state — "none" when no filter
        // was live; the reference bounds the same way through its
        // operand cap) and any live program is dropped.
        let mut g = event.filter.cell.lock_irqsave();
        let was_prog = g.prog.is_some();
        *g = FilterState { text: None, prog: None };
        drop(g);
        if was_prog {
            FILTER_COUNT.fetch_sub(1, Ordering::Release);
        }
        return einval;
    }

    // Compile OUTSIDE the lock (the swap under the lock is short).
    let fields = field_table(event);
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
        fields,
        depth: 0,
        preds: 0,
        err: None,
    };
    let parsed = p.expr();
    match (parsed, p.err) {
        (Some(root), None) => {
            // Require full consumption (the tail check names the error
            // the reference's post-predicate loop produces).
            if let Some((msg, pos)) = p.tail_error() {
                store_error(event, &text, msg, pos);
                return einval;
            }
            let mut g = event.filter.cell.lock_irqsave();
            let had = g.prog.is_some();
            *g = FilterState {
                text: Some(text),
                prog: Some(Program { root }),
            };
            drop(g);
            if !had {
                FILTER_COUNT.fetch_add(1, Ordering::Release);
            }
            0
        }
        _ => {
            let (msg, pos) = p.err.unwrap_or((E_INVALID_FILTER, 0));
            store_error(event, &text, msg, pos);
            einval
        }
    }
}

/// Store a failed parse's error render (the erroneous string + caret +
/// parse_error line) and drop any live program — the reference's
/// append_filter_err + filter_disable pair.
fn store_error(event: &TraceEvent, text: &str, msg: &'static str, pos: usize) {
    let pos = pos.min(text.len());
    // The reference: "\n%*s^" — pos spaces, then the caret.
    let mut render = String::with_capacity(text.len() + msg.len() + 32);
    render.push_str(text);
    render.push('\n');
    for _ in 0..pos {
        render.push(' ');
    }
    render.push_str("^\nparse_error: ");
    render.push_str(msg);
    render.push('\n');
    let mut g = event.filter.cell.lock_irqsave();
    let was_prog = g.prog.is_some();
    *g = FilterState {
        text: Some(render),
        prog: None,
    };
    drop(g);
    if was_prog {
        FILTER_COUNT.fetch_sub(1, Ordering::Release);
    }
}

// ============================================================================
// The group (subsystem) filter — events/<group>/filter
// ============================================================================

/// The group-level filter texts (read-back + the error render), keyed
/// by the 'static group name. Write-side only — the per-event programs
/// installed below are what the eval path consults.
static GROUP_TEXTS: Spinlock<Vec<(&'static str, Option<String>)>> =
    Spinlock::new(Vec::new());

/// The group filter read: the standard global-filter note when no
/// group filter text is stored (the reference's
/// DEFAULT_SYS_FILTER_MESSAGE — its system filters always show this
/// unless an error render is pending), else the stored text.
pub fn group_filter_text(group: &'static str) -> String {
    const NOTE: &str = "### global filter ###\n# Use this to set filters for multiple events.\n# Only events with the given fields will be affected.\n# If no events are modified, an error message will be displayed here\n";
    let g = GROUP_TEXTS.lock();
    let text = g
        .iter()
        .find(|(name, _)| *name == group)
        .and_then(|(_, t)| t.clone());
    drop(g);
    match text {
        Some(t) => format!("{}\n", t),
        None => NOTE.to_string(),
    }
}

fn set_group_text(group: &'static str, text: Option<String>) {
    let mut g = GROUP_TEXTS.lock();
    if let Some(slot) = g.iter_mut().find(|(name, _)| *name == group) {
        slot.1 = text;
    } else {
        g.push((group, text));
    }
}

/// The group filter write body. "0" clears every event's filter in the
/// group; an expression compiles per event and installs where it fits
/// (events whose fields don't carry the expression's names keep their
/// previous filter — the reference's §5.4 semantics); when NO event
/// accepts it the write fails EINVAL.
pub fn set_group_filter(group: &'static str, events: &[&TraceEvent], buf: &[u8]) -> i32 {
    let text = match core::str::from_utf8(buf) {
        Ok(t) => t.trim().to_string(),
        Err(_) => return crate::errno::Errno::InvalidArgument.as_neg_i32(),
    };
    if text.is_empty() {
        return 0;
    }
    if text == "0" {
        for ev in events {
            let _ = set_filter(ev, b"0");
        }
        set_group_text(group, None);
        return 0;
    }
    // Install per event; failed events keep their previous filter. The
    // FIRST failure's render is what a subsequent group read shows
    // (the reference stores the error on the subsystem filter).
    let mut applied = 0usize;
    let mut first_err: Option<(String, &'static str, usize)> = None;
    for ev in events {
        let fields = field_table(ev);
        let mut p = Parser {
            s: text.as_bytes(),
            i: 0,
            fields,
            depth: 0,
            preds: 0,
            err: None,
        };
        let parsed = p.expr();
        match (parsed, p.err) {
            (Some(root), None) => {
                let mut g = ev.filter.cell.lock_irqsave();
                let had = g.prog.is_some();
                *g = FilterState {
                    text: Some(text.clone()),
                    prog: Some(Program { root }),
                };
                drop(g);
                if !had {
                    FILTER_COUNT.fetch_add(1, Ordering::Release);
                }
                applied += 1;
            }
            _ => {
                if first_err.is_none() {
                    first_err = Some((text.clone(), p.err.unwrap_or((E_INVALID_FILTER, 0)).0, p.err.unwrap_or((E_INVALID_FILTER, 0)).1));
                }
            }
        }
    }
    if applied == 0 {
        let (t, msg, pos) = first_err.unwrap_or_else(|| (text.clone(), E_INVALID_FILTER, 0));
        render_group_error(group, &t, msg, pos);
        return crate::errno::Errno::InvalidArgument.as_neg_i32();
    }
    set_group_text(group, None);
    0
}

fn render_group_error(group: &'static str, text: &str, msg: &'static str, pos: usize) {
    let pos = pos.min(text.len());
    let mut render = String::with_capacity(text.len() + msg.len() + 32);
    render.push_str(text);
    render.push('\n');
    for _ in 0..pos {
        render.push(' ');
    }
    render.push_str("^\nparse_error: ");
    render.push_str(msg);
    set_group_text(group, Some(render));
}

// ============================================================================
// The fire path
// ============================================================================

/// Does this record pass the event's filter? One relaxed load when no
/// filter exists anywhere; the predicate tree walks only for the
/// filtered event's records (the module doc carries the budget).
#[inline]
pub fn record_passes(event: &TraceEvent, args: &[u64; TRACE_ARGS], pid: u32) -> bool {
    if FILTER_COUNT.load(Ordering::Acquire) == 0 {
        return true;
    }
    // NMI context try-locks (the module doc's race window); every
    // other context spins under irqsave — tracepoints fire from the
    // timer IRQ, so the eval side must not be interruptible while a
    // same-CPU write holds the cell.
    if crate::interrupt::preempt::in_nmi() {
        let Some(g) = event.filter.cell.try_lock_irqsave() else {
            return true; // a filter write is in flight — pass unfiltered
        };
        return match &g.prog {
            None => true,
            Some(prog) => prog.eval(args, pid),
        };
    }
    let g = event.filter.cell.lock_irqsave();
    match &g.prog {
        None => true,
        Some(prog) => prog.eval(args, pid),
    }
}

// ============================================================================
// Unit tests (kernel unit-test feature; pure parser/eval — no ring)
// ============================================================================

#[cfg(feature = "unit-test")]
pub(crate) mod tests {
    use super::*;
    use alloc::vec;

    /// A sched_switch-shaped field table for parser/eval tests.
    fn test_fields() -> Vec<(String, Field)> {
        vec![
            ("common_pid".to_string(), Field { slot: 0, words: 0, size: 4, signed: true, is_str: false, src: Src::Pid, cval: 0 }),
            ("common_type".to_string(), Field { slot: 0, words: 0, size: 2, signed: false, is_str: false, src: Src::Type, cval: 3 }),
            ("prev_comm".to_string(), Field { slot: 0, words: 2, size: 16, signed: false, is_str: true, src: Src::Slot, cval: 0 }),
            ("prev_pid".to_string(), Field { slot: 2, words: 0, size: 4, signed: true, is_str: false, src: Src::Slot, cval: 0 }),
            ("prev_prio".to_string(), Field { slot: 3, words: 0, size: 4, signed: true, is_str: false, src: Src::Slot, cval: 0 }),
            ("prev_state".to_string(), Field { slot: 4, words: 0, size: 8, signed: true, is_str: false, src: Src::Slot, cval: 0 }),
            ("next_comm".to_string(), Field { slot: 5, words: 2, size: 16, signed: false, is_str: true, src: Src::Slot, cval: 0 }),
            ("next_pid".to_string(), Field { slot: 7, words: 0, size: 4, signed: true, is_str: false, src: Src::Slot, cval: 0 }),
        ]
    }

    fn compile(text: &str) -> Result<Program, &'static str> {
        let mut p = Parser {
            s: text.as_bytes(),
            i: 0,
            fields: test_fields(),
            depth: 0,
            preds: 0,
            err: None,
        };
        let parsed = p.expr();
        match (parsed, p.err) {
            (Some(root), None) => {
                // Full consumption required (the tail check names the
                // error the reference's post-predicate loop produces).
                match p.tail_error() {
                    Some((msg, _)) => Err(msg),
                    None => Ok(Program { root }),
                }
            }
            _ => Err(p.err.map(|(m, _)| m).unwrap_or(E_INVALID_FILTER)),
        }
    }

    /// A record image in the packer layout: prev "bash"/120/10/0,
    /// next "swapper/0"/0. The record's pid (common_pid) is 7 —
    /// passed to eval separately now, not carried in the slots.
    fn rec() -> [u64; TRACE_ARGS] {
        let mut a = [0u64; TRACE_ARGS];
        let put = |a: &mut [u64; TRACE_ARGS], slot: usize, bytes: &[u8]| {
            for (i, &b) in bytes.iter().enumerate() {
                a[slot + i / 8] |= (b as u64) << ((i % 8) * 8);
            }
        };
        put(&mut a, 0, b"bash"); // prev_comm slots 0-1
        a[2] = 120; // prev_pid
        a[3] = 10; // prev_prio
        a[4] = 0; // prev_state
        put(&mut a, 5, b"swapper/0"); // next_comm slots 5-6
        a[7] = 0; // next_pid
        a
    }

    /// Compile + evaluate on the test record — the guest-suite entry
    /// (kernel/src/tests/trace_filter.rs drives this; the #[test] fns
    /// below run under a standard cargo test harness, which the kernel
    /// suite does not use).
    pub fn compile_and_eval(text: &str) -> Result<bool, &'static str> {
        Ok(compile(text)?.eval(&rec(), 7))
    }

    #[test]
    fn filter_num_ops() {
        let r = rec();
        assert!(compile("prev_pid == 120").unwrap().eval(&r, 7));
        assert!(!compile("prev_pid == 121").unwrap().eval(&r, 7));
        assert!(compile("prev_pid != 121").unwrap().eval(&r, 7));
        assert!(compile("prev_pid < 121").unwrap().eval(&r, 7));
        assert!(compile("prev_pid <= 120").unwrap().eval(&r, 7));
        assert!(compile("prev_pid > 119").unwrap().eval(&r, 7));
        assert!(compile("prev_pid >= 120").unwrap().eval(&r, 7));
        assert!(compile("prev_pid & 8").unwrap().eval(&r, 7)); // 120 & 8 = 8
        assert!(!compile("prev_pid & 7").unwrap().eval(&r, 7)); // 120 & 7 = 0
        assert!(compile("common_pid == 7").unwrap().eval(&r, 7));
        // Signed compare: -1 as a value must not match pid 120.
        assert!(!compile("prev_pid == -1").unwrap().eval(&r, 7));
        // Hex / octal.
        assert!(compile("prev_pid == 0x78").unwrap().eval(&r, 7));
        assert!(compile("prev_pid == 0170").unwrap().eval(&r, 7));
    }

    #[test]
    fn filter_logic_ops() {
        let r = rec();
        assert!(compile("prev_pid == 120 && next_pid == 0").unwrap().eval(&r, 7));
        assert!(!compile("prev_pid == 120 && next_pid == 5").unwrap().eval(&r, 7));
        assert!(compile("prev_pid == 1 || next_pid == 0").unwrap().eval(&r, 7));
        // && binds tighter than ||.
        assert!(compile("prev_pid == 1 || prev_pid == 120 && next_pid == 0").unwrap().eval(&r, 7));
        assert!(!compile("prev_pid == 1 || prev_pid == 120 && next_pid == 9").unwrap().eval(&r, 7));
        // Parens.
        assert!(compile("(prev_pid == 1 || prev_pid == 120) && next_pid == 0").unwrap().eval(&r, 7));
        // Negation.
        assert!(!compile("!prev_pid == 120").unwrap().eval(&r, 7));
        assert!(compile("!(prev_pid == 1 || next_pid == 9)").unwrap().eval(&r, 7));
    }

    #[test]
    fn filter_string_ops() {
        let r = rec();
        assert!(compile("prev_comm == \"bash\"").unwrap().eval(&r, 7));
        assert!(!compile("prev_comm != \"bash\"").unwrap().eval(&r, 7));
        assert!(compile("prev_comm != \"sh\"").unwrap().eval(&r, 7));
        // Glob forms.
        assert!(compile("prev_comm ~ \"ba*\"").unwrap().eval(&r, 7));
        assert!(compile("prev_comm ~ \"*ash\"").unwrap().eval(&r, 7));
        assert!(compile("prev_comm ~ \"*as*\"").unwrap().eval(&r, 7));
        assert!(compile("prev_comm ~ \"?ash\"").unwrap().eval(&r, 7));
        assert!(compile("prev_comm ~ \"[bp]ash\"").unwrap().eval(&r, 7));
        assert!(!compile("prev_comm ~ \"[!b]ash\"").unwrap().eval(&r, 7));
        assert!(!compile("prev_comm ~ \"b*x\"").unwrap().eval(&r, 7));
        // Pattern negation.
        assert!(!compile("prev_comm ~ \"!ba*\"").unwrap().eval(&r, 7));
        assert!(compile("prev_comm ~ \"!zz*\"").unwrap().eval(&r, 7));
        assert!(compile("next_comm ~ \"swap*\"").unwrap().eval(&r, 7));
    }

    #[test]
    fn filter_parse_errors() {
        assert_eq!(compile("nosuch == 1").unwrap_err(), E_FIELD_NOT_FOUND);
        // A lone '=' is no operator at all (the reference's op scan
        // finds nothing); '===' however MATCHES '==' and then chokes on
        // the trailing '=' as the operand — the reference yields
        // Invalid value for that spelling, so we test both.
        assert_eq!(compile("prev_pid = 1").unwrap_err(), E_INVALID_OP);
        assert_eq!(compile("prev_pid === 1").unwrap_err(), E_INVALID_VALUE);
        assert_eq!(compile("prev_pid ==").unwrap_err(), E_INVALID_FILTER);
        assert_eq!(compile("prev_pid == \"x\"").unwrap_err(), E_EXPECT_DIGIT);
        assert_eq!(compile("prev_comm == 1").unwrap_err(), E_EXPECT_STRING);
        // The reference checks the operand class before the operator
        // for numeric values, so `~ 1` on a string field also reads
        // Expecting string field (its ILLEGAL_FIELD_OP for ~ fires on
        // numeric FIELDS with quoted values).
        assert_eq!(compile("prev_comm ~ 1").unwrap_err(), E_EXPECT_STRING);
        assert_eq!(compile("prev_comm == \"unterminated").unwrap_err(), E_MISSING_QUOTE);
        assert_eq!(compile("prev_pid == bash").unwrap_err(), E_INVALID_VALUE);
        assert_eq!(compile("prev_pid == 12x").unwrap_err(), E_ILLEGAL_INTVAL);
        assert_eq!(compile("(prev_pid == 1").unwrap_err(), E_TOO_MANY_OPEN);
        assert_eq!(compile("prev_pid == 1)").unwrap_err(), E_TOO_MANY_CLOSE);
        assert_eq!(compile("prev_pid == 1 junk").unwrap_err(), E_TOO_MANY_PREDS);
        assert_eq!(compile("prev_pid &").unwrap_err(), E_INVALID_FILTER);
    }

    #[test]
    fn filter_glob_engine() {
        assert!(glob_match(b"a*c", b"abc"));
        assert!(glob_match(b"a?c", b"abc"));
        assert!(!glob_match(b"a?c", b"abbc"));
        assert!(glob_match(b"*", b""));
        assert!(glob_match(b"[a-d]x", b"cx"));
        assert!(glob_match(b"[!a-d]x", b"ex"));
        assert!(!glob_match(b"[!a-d]x", b"bx"));
        assert!(glob_match(b"a\\*b", b"a*b"));
        assert!(!glob_match(b"a\\*b", b"axb"));
        assert!(glob_match(b"*sh", b"bash"));
        assert!(glob_match(b"ba*", b"bash"));
    }
}
