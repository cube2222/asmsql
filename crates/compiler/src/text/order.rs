//! Comparing strings with constants: whether they are within a range, or in a list.

use super::{SHORT_TEXT, Text, TextVars, compare_texts, equals, length};
use crate::Comparison;
use backend::{Builder, Cond, Function, Label, P, Val, Var, X};
use std::{
    array::from_fn,
    fmt,
    hash::{Hash, Hasher},
    sync::Arc,
};

/// Any odd number with evenly mixed bits, for finding a string in a list.
const HASH_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

/// Strings from one to another, in the order of their bytes.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct TextRange {
    pub from: Option<End>,
    pub to: Option<End>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct End {
    pub text: Arc<[u8]>,
    /// Whether it's part of the range.
    pub included: bool,
}

impl End {
    pub fn new(text: &[u8], included: bool) -> End {
        End { text: text.into(), included }
    }
}

impl TextRange {
    pub fn only(text: &[u8]) -> TextRange {
        let end = Some(End::new(text, true));
        TextRange { from: end.clone(), to: end }
    }

    /// All strings that start with this.
    pub fn starting_with(prefix: &[u8]) -> TextRange {
        TextRange { from: Some(End::new(prefix, true)), to: after_all(prefix).map(|text| End::new(&text, false)) }
    }

    pub fn contains(&self, text: &[u8]) -> bool {
        self.is_after_start(text) && self.is_before_end(text)
    }

    fn is_after_start(&self, text: &[u8]) -> bool {
        self.from.as_ref().is_none_or(|from| *text > *from.text || from.included && *text == *from.text)
    }

    fn is_before_end(&self, text: &[u8]) -> bool {
        self.to.as_ref().is_none_or(|to| *text < *to.text || to.included && *text == *to.text)
    }

    /// Whether there can be a string in both ranges. The other one includes its ends.
    pub fn overlaps(&self, min: Option<&[u8]>, max: Option<&[u8]>) -> bool {
        min.is_none_or(|min| self.is_before_end(min)) && max.is_none_or(|max| self.is_after_start(max))
    }

    /// Only what's in both.
    pub fn and(self, other: TextRange) -> TextRange {
        // At the same place, the end that isn't included is stricter.
        let later = |a: End, b: End| if (&a.text, !a.included) >= (&b.text, !b.included) { a } else { b };
        let earlier = |a: End, b: End| if (&a.text, a.included) <= (&b.text, b.included) { a } else { b };
        TextRange { from: either(self.from, other.from, later), to: either(self.to, other.to, earlier) }
    }

    /// The smallest range with both of them.
    pub fn or(self, other: TextRange) -> TextRange {
        let earlier = |a: End, b: End| if (&a.text, !a.included) <= (&b.text, !b.included) { a } else { b };
        let later = |a: End, b: End| if (&a.text, a.included) >= (&b.text, b.included) { a } else { b };
        TextRange {
            from: self.from.zip(other.from).map(|(a, b)| earlier(a, b)),
            to: self.to.zip(other.to).map(|(a, b)| later(a, b)),
        }
    }

    /// Emits the comparison. The result is 1 or 0. This can start new blocks.
    pub(super) fn emit(&self, f: &mut Builder, text: TextVars) -> Val<X> {
        let ends = [(&self.from, true), (&self.to, false)].into_iter().filter_map(|(end, is_start)| Some((end.as_ref()?, is_start)));
        let ends: Vec<(&End, bool)> = ends.collect();
        let longest = ends.iter().map(|(end, _)| end.text.len()).max().unwrap_or(0);
        let results: Vec<Var<X>> = if longest > SHORT_TEXT {
            let results = ends.into_iter().map(|(end, is_start)| {
                let constant = Text::new(&end.text);
                let constant = [constant.first, constant.rest].map(|number| f.constant::<X>(number));
                let constant = constant.map(|number| f.variable(number));
                let order = compare_texts(f, [text.first, text.rest], constant);
                let zero = f.constant::<X>(0);
                let cond = match (is_start, end.included) {
                    (true, true) => Cond::Ge,
                    (true, false) => Cond::Gt,
                    (false, true) => Cond::Le,
                    (false, false) => Cond::Lt,
                };
                let result = f.compare_x(order, cond, zero);
                f.variable(result)
            });
            results.collect()
        } else if longest <= 4 {
            return self.emit_tiny(f, text);
        } else {
            let start = text.start(f);
            let more = f.ldur_x(start, 4);
            let number = number(f, text.first, more);
            let one = f.constant::<X>(1);
            let results = ends.into_iter().map(|(end, is_start)| {
                let constant = key(&end.text).map(|word| f.constant::<X>(word));
                // Neither of these two is true if they are the same. So if the end is included, it's the opposite of one.
                let (left, right) = if is_start != end.included { (constant, number) } else { (number, constant) };
                let is_below = f.is_below_xx(left[0], left[1], right[0], right[1]);
                let result = if end.included { f.sub_x(one, is_below) } else { is_below };
                f.variable(result)
            });
            results.collect()
        };
        match results[..] {
            [only] => only.fixed(),
            [after, before] => f.and_x(after, before),
            _ => unreachable!("a range has one or two ends"),
        }
    }

    /// The same if no end has more than 4 bytes. Then the first 4 bytes and the length are enough, because longer strings
    /// with the same start come later.
    fn emit_tiny(&self, f: &mut Builder, text: TextVars) -> Val<X> {
        let bytes = f.lsr_x(text.first, 32);
        let bytes = f.rev_x(bytes);
        let len = length(f, text.first);
        let number = f.orr_x(bytes, len);
        let key = |end: &End| key(&end.text)[0] | end.text.len() as u64;
        let from = self.from.as_ref().map_or(0, |from| key(from) + !from.included as u64);
        let Some(to) = &self.to else {
            let from = f.constant::<X>(from);
            return f.compare_x(number, Cond::AboveEq, from);
        };
        let size = (key(to) + to.included as u64).saturating_sub(from);
        let (from, size) = (f.constant::<X>(from), f.constant::<X>(size));
        // If it's before the start, this becomes a large number.
        let distance = f.sub_x(number, from);
        f.compare_x(distance, Cond::Below, size)
    }
}

fn either(a: Option<End>, b: Option<End>, both: impl Fn(End, End) -> End) -> Option<End> {
    match (a, b) {
        (Some(a), Some(b)) => Some(both(a, b)),
        (a, b) => a.or(b),
    }
}

/// The first string that comes after all of those with this prefix, if there is one.
fn after_all(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|byte| *byte < 0xff)?;
    let mut after = prefix[..=last].to_vec();
    after[last] += 1;
    Some(after)
}

/// The first 12 bytes and the length, as two numbers with the same order as the strings, if one of them has at most 12
/// bytes.
fn key(text: &[u8]) -> [u64; 2] {
    let word = |from: usize| u64::from_be_bytes(from_fn(|i| text.get(from + i).copied().unwrap_or(0)));
    [word(0), word(8) & !(u32::MAX as u64) | text.len() as u64]
}

/// The same, given the first number of a string, and its bytes from the fifth one on.
fn number(f: &mut Builder, first: Var<X>, more: Val<X>) -> [Val<X>; 2] {
    let bytes = f.lsr_x(first, 32);
    let bytes = f.rev_x(bytes);
    let more = f.rev_x(more);
    let next = f.lsr_x(more, 32);
    let len = length(f, first);
    [f.orr_x(bytes, next), f.add_x_lsl(len, more, 32)]
}

/// Several strings, and a hash table with them.
pub struct TextList {
    /// Sorted, and all of them are different.
    texts: Vec<Arc<[u8]>>,
    slots: Vec<Text>,
}

/// In place of the length and the first bytes. No string is as long as that.
const EMPTY: Text = Text { first: u64::MAX, rest: 0 };

impl TextList {
    pub fn new(mut texts: Vec<Arc<[u8]>>) -> TextList {
        texts.sort();
        texts.dedup();
        let mut slots = vec![EMPTY; (4 * texts.len()).next_power_of_two()];
        for text in &texts {
            let Text { first, rest } = Text::new(text);
            let last = text.last_chunk().filter(|_| text.len() > SHORT_TEXT).map_or(rest, |last| u64::from_le_bytes(*last));
            let hash = (last.wrapping_mul(HASH_MULTIPLIER) ^ first).wrapping_mul(HASH_MULTIPLIER);
            let mut slot = (hash >> (64 - slots.len().ilog2())) as usize;
            while slots[slot] != EMPTY {
                slot = (slot + 1) % slots.len();
            }
            slots[slot] = Text { first, rest };
        }
        TextList { texts, slots }
    }

    pub fn contains(&self, text: &[u8]) -> bool {
        self.texts.binary_search_by(|other| (**other).cmp(text)).is_ok()
    }

    pub fn range(&self) -> TextRange {
        let end = |text: Option<&Arc<[u8]>>| Some(End { text: text.expect("lists aren't empty").clone(), included: true });
        TextRange { from: end(self.texts.first()), to: end(self.texts.last()) }
    }

    /// The memory that its code reads.
    pub(super) fn memory(&self) -> impl Iterator<Item = &[u8]> {
        let slots = unsafe { std::slice::from_raw_parts(self.slots.as_ptr().cast(), size_of_val(&self.slots[..])) };
        self.texts.iter().map(|text| &**text).chain([slots])
    }

    /// Emits the lookup. The result is 1 or 0. This can start new blocks.
    pub(super) fn emit(&self, f: &mut Builder, text: TextVars) -> Val<X> {
        // A few comparisons without any branches are faster than the hash table.
        const FEW: usize = 4;
        if self.texts.len() <= FEW && self.texts.iter().all(|text| text.len() <= SHORT_TEXT) {
            let same: Vec<Val<X>> = self.texts.iter().map(|other| equals(f, text.first, text.rest, other)).collect();
            return same.into_iter().reduce(|a, b| f.orr_x(a, b)).expect("lists aren't empty");
        }
        let zero = f.mov_x_imm(0);
        let result = f.variable(zero);
        let len = length(f, text.first);
        let len = f.variable(len);
        // The last 8 bytes, or all after the first 4 if it's short.
        let short = f.add_p_imm(text.place, 8);
        let long = super::address(f, text.rest);
        let long = f.add_p(long, len);
        let long = f.sub_p_imm(long, 8);
        let most = f.constant::<X>(SHORT_TEXT as u64);
        let last = f.select_p(len, Cond::BelowEq, most, short, long);
        let last = f.ldr_x(last, 0);
        let multiplier = f.constant::<X>(HASH_MULTIPLIER);
        let mixed = f.mul_x(last, multiplier);
        let mixed = f.eor_x(mixed, text.first);
        let hash = f.mul_x(mixed, multiplier);
        let slot = f.lsr_x(hash, 64 - self.slots.len().ilog2() as usize);
        let slot = f.variable(slot);

        let (found, done) = (f.label(), f.label());
        let next = f.place_here();
        let slots = f.constant::<P>(self.slots.as_ptr() as u64);
        let at = f.add_p_scaled(slots, slot, 4);
        let (first, rest) = f.ldp_x(at, 0);
        let rest = f.variable(rest);
        let after = f.add_x_imm(slot, 1);
        let last = f.constant::<X>(self.slots.len() as u64 - 1);
        let after = f.and_x(after, last);
        f.set(slot, after);
        let empty = f.constant::<X>(EMPTY.first);
        f.branch_x(first, Cond::Eq, empty, done);
        f.branch_x(first, Cond::Ne, text.first, next);
        branch_unless_same(f, len, [text.rest, rest], next);
        f.place(found);
        let one = f.mov_x_imm(1);
        f.set(result, one);
        f.place(done);
        f.get(result)
    }
}

impl PartialEq for TextList {
    fn eq(&self, other: &Self) -> bool {
        self.texts == other.texts
    }
}

impl Eq for TextList {}

impl Hash for TextList {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.texts.hash(state);
    }
}

impl fmt::Debug for TextList {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.texts.iter().map(|text| String::from_utf8_lossy(text))).finish()
    }
}

impl fmt::Debug for TextRange {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let end = |end: &Option<End>| end.as_ref().map_or(String::new(), |end| format!("{:?}", String::from_utf8_lossy(&end.text)));
        let is_open = |end: &Option<End>| end.as_ref().is_some_and(|end| !end.included);
        write!(f, "{}{}..{}{}", if is_open(&self.from) { "after " } else { "" }, end(&self.from), if is_open(&self.to) { "" } else { "=" }, end(&self.to))
    }
}

/// Goes on if two strings are the same, given their second numbers. Their first ones have to be the same already.
fn branch_unless_same(f: &mut Builder, len: Var<X>, rests: [Var<X>; 2], to: Label) {
    let (long, done) = (f.label(), f.label());
    f.branch_x_imm(len, Cond::Above, SHORT_TEXT, long);
    f.branch_x(rests[0], Cond::Ne, rests[1], to);
    f.jump(done);

    f.place(long);
    let starts = rests.map(|rest| {
        let start = super::address(f, rest);
        f.variable(start)
    });
    let branch = |f: &mut Builder, at: Var<X>| {
        let [a, b] = starts.map(|start| {
            let at = f.add_p(start, at);
            f.ldr_x(at, 0)
        });
        f.branch_x(a, Cond::Ne, b, to);
    };
    let last = f.sub_x_imm(len, 8);
    let last = f.variable(last);
    let at = f.constant::<X>(4);
    let at = f.variable(at);
    let next = f.place_here();
    branch(f, at);
    let after = f.add_x_imm(at, 8);
    f.set(at, after);
    f.branch_x(at, Cond::Below, last, next);
    branch(f, last);
    f.place(done);
}

/// Emits the comparison of two strings, each given by its two numbers. The result is 1 or 0. This starts new blocks.
pub fn compare_with(f: &mut Builder, op: Comparison, left: [Var<X>; 2], right: [Var<X>; 2]) -> Val<X> {
    let cond = match op {
        Comparison::Lt => Cond::Lt,
        Comparison::Le => Cond::Le,
        Comparison::Gt => Cond::Gt,
        Comparison::Ge => Cond::Ge,
        Comparison::Eq | Comparison::Ne => {
            let [same, different] = [op == Comparison::Eq, op == Comparison::Ne].map(|result| f.constant::<X>(result as u64));
            let result = f.variable(different);
            let done = f.label();
            f.branch_x(left[0], Cond::Ne, right[0], done);
            let len = length(f, left[0]);
            let len = f.variable(len);
            branch_unless_same(f, len, [left[1], right[1]], done);
            f.set(result, same);
            f.place(done);
            return f.get(result);
        }
    };
    let order = compare_texts(f, left, right);
    let zero = f.constant::<X>(0);
    f.compare_x(order, cond, zero)
}

/// Takes two columns with strings, how many rows there are, and where to write the results, which have 32 bits.
/// Always returns 0.
pub type CompareFn = unsafe extern "C" fn(*const Text, *const Text, usize, *mut u8) -> u64;

/// The kernel that compares two columns.
pub fn compare_columns(op: Comparison) -> Function {
    let mut f = Builder::new();
    let inputs = [f.parameter::<P>(), f.parameter::<P>()];
    let (left, out) = (f.parameter::<X>(), f.parameter::<P>());
    let done = f.label();
    f.branch_zero(left, done);
    let start = f.place_here();
    let [a, b] = inputs.map(|input| {
        let (first, rest) = f.ldp_x(input, 0);
        [f.variable(first), f.variable(rest)]
    });
    let result = compare_with(&mut f, op, a, b);
    f.str_w(result, out, 0);
    for (pointer, by) in [(inputs[0], size_of::<Text>()), (inputs[1], size_of::<Text>()), (out, 4)] {
        let next = f.add_p_imm(pointer, by);
        f.set(pointer, next);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, start);
    f.place(done);
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    f.finish()
}
