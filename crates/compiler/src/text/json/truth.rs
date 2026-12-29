//! Kernels for [conditions](super::condition) in paths. A condition is a few checks of single values, and some logic:
//!
//! ```text
//! $[*] ? (@.price > 90 && !(@.name starts with "a"))        check 0 && !(check 1)
//!
//! {"name": "b", "price": 95}    true: 0      false: 1       true
//! {"name": 7,   "price": 95}    true: 0      false: -       unknown, because a number doesn't start with anything
//! {"price": 95}                 true: 0      false: 1       true
//! ```
//!
//! Each check happens as soon as its value is found, while going through an object once. It leaves one bit if it's true, and another one if it's false. At the end of the object, the
//! condition only needs these. As long as there's no value, a check is false.
//!
//! Where an array stands for its values, a string is written in an unusual way, or a number doesn't fit in a float, the simple version decides.

use super::{
    Form, Step,
    condition::Filter,
    convert,
    find::{Node, Texts, any_bits, differs},
    string::escaped,
};
use crate::{Comparison, ConstantText, text::compare_texts};
use backend::{B16, BitRange, Builder, Cond, Label, Mask, P, Val, Var, X};
use std::{array::from_fn, ops::Range, sync::Arc};

/// What a value is compared with.
#[derive(Clone, Debug)]
pub enum Check {
    Number(Comparison, f64),
    Text(Comparison, ConstantText),
    Boolean(Comparison, bool),
    Null(Comparison),
    StartsWith(ConstantText),
    /// Whether there's any value.
    Exists,
}

/// How the checks are put together, each given by its number.
#[derive(Clone, Debug)]
pub enum Logic {
    Check(usize),
    All(Vec<Logic>),
    Any(Vec<Logic>),
    Not(Box<Logic>),
    IsUnknown(Box<Logic>),
}

#[derive(Debug)]
pub struct Checks {
    /// Each with the keys that lead to its value.
    pub all: Vec<(Vec<Step>, Check)>,
    pub logic: Logic,
}

/// Where the bits start for the checks that are false.
const FALSE: usize = 32;

impl Checks {
    /// How many there can be in a condition.
    pub const MOST: usize = 16;

    /// The constants that the kernel reads.
    pub fn memory(&self) -> Vec<Range<usize>> {
        let constant = |check: &Check| if let Check::Text(_, constant) | Check::StartsWith(constant) = check { Some(constant.memory()) } else { None };
        self.all.iter().filter_map(|(_, check)| constant(check)).collect()
    }
}

/// Whether this is how a string is usually written, without its quotes.
fn is_plain(text: &[u8]) -> bool {
    escaped(text) == text
}

impl Check {
    /// `None` for constants that need the simple version.
    pub fn compare(op: Comparison, constant: &[u8], text: impl Fn(&[u8]) -> Option<Vec<u8>>) -> Option<Check> {
        Some(match constant[0] {
            b'n' => Check::Null(op),
            b't' | b'f' => Check::Boolean(op, constant[0] == b't'),
            b'"' => Check::Text(op, ConstantText::new(&text(constant)?)),
            _ => {
                let number = str::from_utf8(constant).ok()?;
                let float: f64 = number.parse().ok()?;
                // A larger whole number could be the same as another one after rounding.
                let is_exact = number.parse::<i128>().is_err() || float.abs() < (1u64 << 53) as f64;
                if !float.is_finite() || !is_exact {
                    return None;
                }
                Check::Number(op, float)
            }
        })
    }

    pub fn starts_with(start: &[u8]) -> Option<Check> {
        is_plain(start).then(|| Check::StartsWith(ConstantText::new(start)))
    }
}

/// Where to go on after a check.
#[derive(Clone, Copy)]
struct Results {
    yes: Label,
    no: Label,
    unknown: Label,
}

impl Results {
    fn of(self, is_true: bool) -> Label {
        if is_true { self.yes } else { self.no }
    }
}

impl Texts {
    /// Before looking at a value: nothing is known.
    pub fn start_checks(&mut self) {
        let (checks, bits) = self.checks.as_ref().expect("there's a condition");
        let start = self.f.constant::<X>(((1 << checks.all.len()) - 1) << FALSE);
        self.f.set(*bits, start);
    }

    /// Does this check for the value that starts here, and goes on.
    pub fn check(&mut self, number: usize) {
        let (checks, state) = self.checks.clone().expect("there's a condition");
        let results = Results { yes: self.f.label(), no: self.missing, unknown: self.f.label() };
        let byte = self.f.ldrb(self.at, 0);
        match &checks.all[number].1 {
            Check::Exists => self.f.jump(results.yes),
            Check::Null(op) => {
                self.f.branch_x_imm(byte, Cond::Eq, b'[' as usize, self.unusual);
                self.f.branch_x_imm(byte, Cond::Eq, b'n' as usize, results.of(op.holds(0, 0)));
                self.f.jump(results.of(*op == Comparison::Ne));
            }
            Check::Boolean(op, constant) => {
                for (first, value) in [(b't', true), (b'f', false)] {
                    self.f.branch_x_imm(byte, Cond::Eq, first as usize, results.of(op.holds(value as i64, *constant as i64)));
                }
                self.other_type(byte, *op, results);
            }
            Check::Number(op, constant) => {
                let is_number = self.f.label();
                let digit = self.f.sub_x_imm(byte, b'0' as usize);
                self.f.branch_x_imm(digit, Cond::Below, 10, is_number);
                self.f.branch_x_imm(byte, Cond::Eq, b'-' as usize, is_number);
                self.other_type(byte, *op, results);
                self.f.place(is_number);
                convert::compare(self, *op, *constant, results.yes);
            }
            Check::Text(op, constant) => {
                let is_string = self.f.label();
                self.f.branch_x_imm(byte, Cond::Eq, b'"' as usize, is_string);
                self.other_type(byte, *op, results);
                self.f.place(is_string);
                match op {
                    Comparison::Eq | Comparison::Ne if is_plain(constant.bytes()) => {
                        self.starts_with(constant.bytes(), true, results.of(*op == Comparison::Eq));
                        self.f.jump(results.of(*op == Comparison::Ne));
                    }
                    _ => self.compare_text(*op, constant, results),
                }
            }
            Check::StartsWith(start) => {
                let is_string = self.f.label();
                self.f.branch_x_imm(byte, Cond::Eq, b'"' as usize, is_string);
                self.f.branch_x_imm(byte, Cond::Eq, b'[' as usize, self.unusual);
                self.f.jump(results.unknown);
                self.f.place(is_string);
                if start.bytes().is_empty() {
                    self.f.jump(results.yes);
                } else {
                    self.starts_with(start.bytes(), false, results.yes);
                    self.f.jump(results.no);
                }
            }
        }
        // It was false before that.
        let (is_true, is_false) = (1u64 << number, 1u64 << (FALSE + number));
        for (label, changed) in [(results.yes, is_true | is_false), (results.unknown, is_false)] {
            let f = &mut self.f;
            f.place(label);
            let changed = f.constant::<X>(changed);
            let bits = f.eor_x(state, changed);
            f.set(state, bits);
            f.jump(results.no);
        }
    }

    /// What it means to compare a value with one of another type.
    fn other_type(&mut self, byte: Val<X>, op: Comparison, results: Results) {
        self.f.branch_x_imm(byte, Cond::Eq, b'[' as usize, self.unusual);
        self.f.branch_x_imm(byte, Cond::Eq, b'n' as usize, results.of(op == Comparison::Ne));
        self.f.jump(results.unknown);
    }

    /// Jumps to `yes` if the string that starts here is this one, or starts with it.
    fn starts_with(&mut self, text: &[u8], is_all: bool, yes: Label) {
        let (no, f) = (self.f.label(), &mut self.f);
        let wanted = [&b"\""[..], text, if is_all { b"\"" } else { b"" }].concat();
        let (left, least) = (f.distance(self.end, self.at), f.constant::<X>(wanted.len() as u64));
        // Escapes only make it longer.
        f.branch_x(left, Cond::Lt, least, no);
        let different = differs(f, self.at, &wanted);
        f.branch_zero(different, yes);
        if !text.is_empty() {
            // It can still be the same, if there's an escape where they differ.
            let some = slashes(f, self.at, text.len());
            f.branch_not_zero(some, self.unusual);
        }
        f.place(no);
    }

    fn compare_text(&mut self, op: Comparison, constant: &ConstantText, results: Results) {
        // Nobody needs the text after this.
        let strings = self.f.variable(self.strings.fixed());
        let left = self.value(Form::Text);
        let f = &mut self.f;
        f.set(self.strings, strings.fixed());
        let left = left.map(|number| f.variable(number));
        let text = constant.text();
        let right = [text.first, text.rest].map(|number| {
            let number = f.constant::<X>(number);
            f.variable(number)
        });
        let order = compare_texts(f, left, right);
        let cond = match op {
            Comparison::Eq => Cond::Eq,
            Comparison::Ne => Cond::Ne,
            Comparison::Lt => Cond::Lt,
            Comparison::Le => Cond::Le,
            Comparison::Gt => Cond::Gt,
            Comparison::Ge => Cond::Ge,
        };
        f.branch_x_imm(order, cond, 0, results.yes);
        f.jump(results.no);
    }

    /// 1 if the condition is true after all checks, or if it `is` false, and otherwise 0.
    pub fn outcome(&mut self, is: bool) -> Val<X> {
        let (checks, bits) = self.checks.clone().expect("there's a condition");
        checks.logic.outcome(&mut self.f, bits, is)
    }

    /// If this value is an array, each of its values counts.
    pub fn leave_out_arrays(&mut self) {
        let byte = self.f.ldrb(self.at, 0);
        self.f.branch_x_imm(byte, Cond::Eq, b'[' as usize, self.unusual);
    }

    /// Writes whether a condition is true for the value that starts here, or nothing if it's unknown.
    /// That's the only function.
    pub fn holds(&mut self, filter: &Filter, node: &Node) {
        let (known, missing) = (self.f.label(), self.missing);
        let before = self.use_checks(filter);
        self.start_checks();
        self.missing = known;
        self.follow_checks(node);
        self.f.place(known);
        self.missing = missing;
        let [is_true, is_false] = [true, false].map(|is| self.outcome(is));
        self.checks = before;
        let is_true = self.f.variable(is_true);
        let is_known = self.f.orr_x(is_true, is_false);
        self.f.branch_zero(is_known, missing);
        self.set_result(0);
        let zero = self.f.constant::<X>(0);
        let is_true = self.f.get(is_true);
        self.write([is_true, zero]);
    }

    /// From now on, all checks are about this condition. Returns the one before.
    pub fn use_checks(&mut self, filter: &Filter) -> Option<(Arc<Checks>, Var<X>)> {
        let checks = filter.checks().expect("others have no kernel").clone();
        let bits = self.f.uninitialized();
        self.checks.replace((checks, bits))
    }
}

impl Logic {
    fn outcome(&self, f: &mut Builder, bits: Var<X>, is: bool) -> Val<X> {
        match self {
            Logic::Check(number) => f.ubfx_x(bits, BitRange { start: (number + if is { 0 } else { FALSE }) as u32, len: 1 }),
            Logic::All(parts) | Logic::Any(parts) => {
                // All of them have to be true, but one is enough for false. For the other one, it's the other way round.
                let needs_all = matches!(self, Logic::All(_)) == is;
                let parts: Vec<Val<X>> = parts.iter().map(|part| part.outcome(f, bits, is)).collect();
                parts.into_iter().reduce(|a, b| if needs_all { f.and_x(a, b) } else { f.orr_x(a, b) }).expect("it isn't empty")
            }
            Logic::Not(part) => part.outcome(f, bits, !is),
            Logic::IsUnknown(part) => {
                let [is_true, is_false] = [true, false].map(|is| part.outcome(f, bits, is));
                let is_known = f.orr_x(is_true, is_false);
                let one = f.constant::<X>(1);
                if is { f.eor_x(is_known, one) } else { is_known }
            }
        }
    }
}

/// Not 0 if there's a backslash in this many bytes of the string that starts here, or maybe also after a shorter one.
fn slashes(f: &mut Builder, at: Var<P>, len: usize) -> Val<X> {
    let slash = f.constant::<B16>([b'\\'; 16]);
    if len > 16 {
        let hits = (0..len - 16).step_by(16).chain([len - 16]).map(|from| {
            let place = f.add_bytes(at, from + 1);
            let bytes = f.ldr_q(place, 0);
            f.cmeq_16b(bytes.cast(), slash)
        });
        let hits: Vec<Val<B16>> = hits.collect();
        let hits = hits.into_iter().reduce(|a, b| f.orr(a, b)).expect("it isn't empty");
        return any_bits(f, hits);
    }
    let place = f.add_p_imm(at, 1);
    let bytes = f.ldr_q(place, 0).cast();
    let quote = f.constant::<B16>([b'"'; 16]);
    // Four bits for each byte. Nothing after the first quote counts.
    let [slashes, quotes] = [slash, quote].map(|byte| {
        let hits = f.cmeq_16b(bytes, byte);
        let hits = f.shrn_8b(hits.cast(), 4);
        f.fmov_x_d(hits)
    });
    let before = f.sub_x_imm(quotes, 1);
    let before = f.bic_x(before, quotes);
    let slashes = f.and_x(slashes, before);
    if len == 16 { slashes } else { f.and_x_imm(slashes, Mask(BitRange { start: 0, len: 4 * len as u32 })) }
}

/// Where the value is that a path leads to after a condition. That's only known at the end.
#[derive(Clone, Copy)]
pub struct Held {
    pub from: Var<P>,
    pub to: Var<P>,
}

impl Held {
    pub fn new(f: &mut Builder) -> Held {
        let [from, to] = from_fn(|_| f.uninitialized());
        Held { from, to }
    }
}
