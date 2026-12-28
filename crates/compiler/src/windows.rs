//! Kernels for window functions, once the rows are sorted: they find out which rows belong together, and add up what's kept for each row and
//! those before it. What's special about a query is in pipelines, see [`Windows`](crate::Windows).
//!
//! Rows are next to each other in memory, and have numbers, starting with 0. They consist of groups at several levels, for example
//! partitions and the rows in there that have the same order:
//!
//! ```text
//! rows           a1  a1  a2  b1  b1  b1  b3        PARTITION BY a letter ORDER BY a digit
//! flags          11  00  10  11  00  00  10        which levels a new group starts at, with the first one as the lowest bit
//! groups 0       (0, 0), (3, 2), (7, 4)            for each partition its first row, and the number of its first group at level 1
//! groups 1       0, 2, 3, 6, 7                     for each of these its first row
//! ```
//!
//! The end of a group is where the next one starts. So there's one more at the end, which these kernels don't know about.

use crate::{Merge, Text, compare_texts, generate::{branch_if_different, change_of_product}, merge_spreads, multiplied, products_of};
use backend::{BitRange, Builder, Cond, D, D2, Function, Label, Mask, P, Val, Var, X};
use std::{cmp::Ordering, mem::offset_of};

/// How many levels there can be, one for each bit of a flag.
pub const MOST_LEVELS: usize = 8;

/// Which rows belong together: those with the same first bits, and the same first texts that are keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct KeyEnd {
    pub bits: usize,
    pub texts: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WindowKernel {
    /// Finds the groups at all levels. Each level splits the groups of the one before. `texts` says at which word of a row the texts are.
    FindGroups { words: usize, levels: Vec<KeyEnd>, texts: Vec<usize> },
    /// Merges each record into the one before it. All of their fields have 64 bits.
    AddUp { fields: Vec<AddedUp>, writes: bool },
}

/// How a field of a record is added up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AddedUp {
    pub merge: Merge,
    /// The level whose groups start again. Sums that are exact can go on forever, because what's between two rows is their difference.
    pub level: Option<usize>,
}

/// What the kernels and the pipelines for window functions work with. Each one only uses some of it.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct WindowState {
    /// The number of the first row in the input.
    pub first: u64,
    /// For all rows.
    pub flags: *mut u8,
    /// For all groups of each level: the number of the first row, and those of the first groups at each of the later levels.
    pub groups: [*mut u64; MOST_LEVELS],
    /// For each level, how many groups start before the first row of the input.
    pub counts: [u64; MOST_LEVELS],
    /// 1 if the first row starts new groups, whatever comes before it, and otherwise 0.
    pub is_start: u64,
    /// The fields of the record before the first one, which are replaced by the last one's.
    pub before: *mut i64,
    /// The one of the first row. There's another one before it, with zeros.
    pub records: *const i64,
    /// For each list, the numbers of its rows, and a last one that's larger than any other.
    pub lists: *const *const u64,
    /// For each [`Searched`](crate::Searched), the numbers that were found for the row with the number 0.
    pub searched: *const *const u64,
    /// For each [`Slid`](crate::Slid), the merged record of the frame of this row.
    pub slid: *const *const i64,
}

/// Takes rows or records, how many there are, and everything else.
pub type WindowFn = unsafe extern "C" fn(input: *mut i64, rows: usize, state: *mut WindowState) -> u64;

/// How many numbers there are for each group of a level.
pub fn group_size(level: usize, levels: usize) -> usize {
    levels - level
}

impl WindowKernel {
    pub fn generate(&self) -> Function {
        match self {
            WindowKernel::FindGroups { words, levels, texts } => find_groups(*words, levels, texts),
            WindowKernel::AddUp { fields, writes } => add_up(fields, *writes),
        }
    }
}

/// Adds what one thread has at the end of its rows to what's before these, like [`WindowKernel::AddUp`]. `starts_again` says whether a group at a
/// level starts in these rows.
pub fn add_records(fields: &[AddedUp], starts_again: impl Fn(usize) -> bool, before: &mut [i64], record: &[i64]) {
    let mut field = 0;
    while field < fields.len() {
        if fields[field].level.is_some_and(&starts_again) {
            // Nothing was added yet. The others don't matter then.
            let cleared: &[usize] = match fields[field].merge {
                Merge::Text { .. } => &[2],
                Merge::Spread { is_of_pairs: false } => &[0, 2, 3],
                Merge::Spread { is_of_pairs: true } => &[0, 3, 4, 5, 6, 7],
                _ => &[0],
            };
            cleared.iter().for_each(|other| before[field + other] = 0);
        }
        let float = |bits: i64| f64::from_bits(bits as u64);
        let text = |numbers: &[i64]| Text { first: numbers[field] as u64, rest: numbers[field + 1] as u64 };
        match fields[field].merge {
            Merge::Add => before[field] = before[field].wrapping_add(record[field]),
            Merge::Max => before[field] = (before[field] as u64).max(record[field] as u64) as i64,
            Merge::AddFloats => before[field] = (float(before[field]) + float(record[field])).to_bits() as i64,
            Merge::MultiplyFloats => before[field] = multiplied(before[field], record[field]),
            Merge::Or => before[field] |= record[field],
            Merge::Xor => before[field] ^= record[field],
            Merge::Text { largest } => {
                let order = unsafe { text(record).bytes().cmp(text(before).bytes()) };
                let is_better = before[field + 2] == 0 || order == if largest { Ordering::Greater } else { Ordering::Less };
                if record[field + 2] != 0 && is_better {
                    before[field..field + 3].copy_from_slice(&record[field..field + 3]);
                }
                field += 2;
            }
            merge @ Merge::Spread { .. } => {
                let fields = field..field + merge.fields();
                merge_spreads(&mut before[fields.clone()], &record[fields]);
                field += merge.fields() - 1;
            }
            Merge::Same | Merge::Pieces | Merge::Sketch | Merge::Rest | Merge::OfSpread | Merge::Best | Merge::BestText | Merge::OfBest => unreachable!("keys and pieces aren't kept, and the others belong to the first one"),
        }
        field += 1;
    }
}

pub fn load_x(f: &mut Builder, from: Var<P>, offset: usize) -> Var<X> {
    let number = f.ldr_x(from, offset);
    f.variable(number)
}

pub fn load_p(f: &mut Builder, from: Var<P>, offset: usize) -> Var<P> {
    let pointer = f.ldr_p(from, offset);
    f.variable(pointer)
}

/// The bit of a level in a flag.
fn bit(level: usize) -> BitRange {
    BitRange { start: level as u32, len: 1 }
}

/// Goes on with the next one of these if any are left.
fn next(f: &mut Builder, pointers: &[(Var<P>, usize)], left: Var<X>, start: Label) {
    for (pointer, size) in pointers {
        let after = f.add_bytes(*pointer, *size);
        f.set(*pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, start);
}

fn find_groups(words: usize, levels: &[KeyEnd], texts: &[usize]) -> Function {
    let mut f = Builder::new();
    let (row, left, state) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let done = f.label();
    f.branch_zero(left, done);
    let last = levels.last().expect("there is at least one level");
    let texts = &texts[..last.texts];
    let number = load_x(&mut f, state, offset_of!(WindowState, first));
    let flags = f.ldr_p(state, offset_of!(WindowState, flags));
    let flags = f.add_p(flags, number);
    let flags = f.variable(flags);
    let counts: Vec<Var<X>> = (0..levels.len()).map(|level| load_x(&mut f, state, offset_of!(WindowState, counts) + level * 8)).collect();
    let groups: Vec<Var<P>> = counts.iter().enumerate().map(|(level, count)| {
        let first = f.ldr_p(state, offset_of!(WindowState, groups) + level * 8);
        let size = f.constant::<X>(group_size(level, levels.len()) as u64 * 8);
        let next = f.madd_p(first, *count, size);
        f.variable(next)
    }).collect();
    // The very first row is compared with itself, because there may be nothing before it. Then it starts new groups in any case.
    let is_start = f.ldr_x(state, offset_of!(WindowState, is_start));
    let (zero, all) = (f.constant::<X>(0), f.constant::<X>((1 << levels.len()) - 1));
    let forced = f.select_x(is_start, Cond::Ne, zero, all, zero);
    let forced = f.variable(forced);
    let size = f.constant::<X>(words as u64 * 8);
    let before = f.sub_p(row, size);
    let before = f.select_p(is_start, Cond::Ne, zero, row, before);
    let before = f.variable(before);
    let previous: Vec<Var<X>> = (0..last.bits.div_ceil(64)).map(|word| load_x(&mut f, before, word * 8)).collect();
    let previous_texts: Vec<[Var<X>; 2]> = texts.iter().map(|at| [0, 1].map(|half| load_x(&mut f, before, (at + half) * 8))).collect();

    let start = f.place_here();
    let differences: Vec<Val<X>> = previous.iter().enumerate().map(|(word, previous)| {
        let new = f.ldr_x(row, word * 8);
        let difference = f.eor_x(new, *previous);
        f.set(*previous, new);
        difference
    }).collect();
    let flag = f.get(forced);
    let flag = f.variable(flag);
    f.set(forced, zero);
    // Everything that has to be the same at a level, also has to be at all after it.
    let mut whole: Option<Val<X>> = None;
    let mut compared = 0;
    let mut new: Option<(usize, Val<X>)> = None;
    for (level, KeyEnd { bits, .. }) in levels.iter().enumerate().filter(|(_, end)| end.bits > 0) {
        for difference in &differences[compared..bits / 64] {
            whole = Some(whole.map_or(*difference, |whole| f.orr_x(whole, *difference)));
        }
        compared = bits / 64;
        let any = match (whole, bits % 64) {
            (Some(whole), 0) => whole,
            (whole, rest) => {
                let part = f.lsr_x(differences[compared], 64 - rest);
                whole.map_or(part, |whole| f.orr_x(whole, part))
            }
        };
        let is_new = match new {
            Some((same, is_new)) if same == *bits => is_new,
            _ => f.compare_x_imm(any, Cond::Ne, 0),
        };
        new = Some((*bits, is_new));
        let is_new = if level == 0 { is_new } else { f.lsl_x(is_new, level) };
        let more = f.orr_x(flag, is_new);
        f.set(flag, more);
    }
    for (number, (at, previous)) in texts.iter().zip(&previous_texts).enumerate() {
        // Only if everything before it is the same.
        let first_level = levels.iter().position(|end| end.texts > number).expect("the last level has all of them");
        let [first, rest] = [0, 1].map(|half| load_x(&mut f, row, (at + half) * 8));
        let (different, next) = (f.label(), f.label());
        let is_known = f.ubfx_x(flag, bit(first_level));
        f.branch_not_zero(is_known, next);
        f.branch_x(first, Cond::Ne, previous[0], different);
        branch_if_different(&mut f, first, [rest, previous[1]], false, different);
        f.jump(next);
        f.place(different);
        let mask = f.constant::<X>(((1 << levels.len()) - (1 << first_level)) as u64);
        let more = f.orr_x(flag, mask);
        f.set(flag, more);
        f.place(next);
        for (previous, new) in previous.iter().zip([first, rest]) {
            f.set(*previous, new.fixed());
        }
    }
    f.strb(flag.fixed(), flags, 0);
    // Written in any case, but only kept if the next ones go somewhere else.
    for (level, group) in groups.iter().enumerate() {
        f.str_x(number.fixed(), *group, 0);
        for (i, count) in counts[level + 1..].iter().enumerate() {
            f.str_x(count.fixed(), *group, (i + 1) * 8);
        }
    }
    for (level, (group, count)) in groups.iter().zip(&counts).enumerate() {
        let after = f.add_bytes(*group, group_size(level, levels.len()) * 8);
        let after = f.select_bits_p(flag, Mask(bit(level)), after, group.fixed());
        f.set(*group, after);
        let is_new = f.ubfx_x(flag, bit(level));
        let more = f.add_x(*count, is_new);
        f.set(*count, more);
    }
    let after = f.add_x_imm(number, 1);
    f.set(number, after);
    next(&mut f, &[(row, words * 8), (flags, 1)], left, start);
    for (level, count) in counts.iter().enumerate() {
        f.str_x(count.fixed(), state, offset_of!(WindowState, counts) + level * 8);
    }
    f.place(done);
    let ok = f.constant(0);
    f.ret(ok);
    f.finish()
}

/// What was added up so far for one or more fields.
pub enum Sum {
    Number(Var<X>),
    Largest(Var<X>),
    Float(Var<D2>),
    /// See [`Merge::MultiplyFloats`].
    Product(Var<D2>),
    Bits { bits: Var<X>, is_xor: bool },
    Text { numbers: [Var<X>; 3], largest: bool },
    /// The count, and the floats after it, see [`Merge::Spread`].
    Spread(Var<X>, Vec<Var<D2>>),
}

impl Sum {
    pub fn load(f: &mut Builder, merge: Merge, from: Var<P>, field: usize) -> Sum {
        let mut number = |field: usize| load_x(f, from, field * 8);
        match merge {
            Merge::Add => Sum::Number(number(field)),
            Merge::Max => Sum::Largest(number(field)),
            Merge::Text { largest } => Sum::Text { numbers: [0, 1, 2].map(|i| number(field + i)), largest },
            Merge::AddFloats => Sum::Float(float(f, from, field)),
            Merge::MultiplyFloats => Sum::Product(float(f, from, field)),
            Merge::Or | Merge::Xor => Sum::Bits { bits: number(field), is_xor: merge == Merge::Xor },
            Merge::Spread { .. } => Sum::Spread(number(field), (1..merge.fields()).map(|i| float(f, from, field + i)).collect()),
            Merge::Same | Merge::Pieces | Merge::Sketch | Merge::Rest | Merge::OfSpread | Merge::Best | Merge::BestText | Merge::OfBest => unreachable!("keys and pieces aren't kept, and the others belong to the first one"),
        }
    }

    /// Without any rows, all fields are 0.
    pub fn empty(f: &mut Builder, merge: Merge) -> Sum {
        let sum = match merge {
            Merge::Add => Sum::Number(f.uninitialized()),
            Merge::Max => Sum::Largest(f.uninitialized()),
            Merge::Text { largest } => Sum::Text { numbers: [(); 3].map(|()| f.uninitialized()), largest },
            Merge::AddFloats => Sum::Float(f.uninitialized()),
            Merge::MultiplyFloats => Sum::Product(f.uninitialized()),
            Merge::Or | Merge::Xor => Sum::Bits { bits: f.uninitialized(), is_xor: merge == Merge::Xor },
            Merge::Spread { .. } => Sum::Spread(f.uninitialized(), (1..merge.fields()).map(|_| f.uninitialized()).collect()),
            Merge::Same | Merge::Pieces | Merge::Sketch | Merge::Rest | Merge::OfSpread | Merge::Best | Merge::BestText | Merge::OfBest => unreachable!("keys and pieces aren't kept, and the others belong to the first one"),
        };
        sum.clear(f);
        sum
    }

    pub fn clear(&self, f: &mut Builder) {
        let (numbers, floats) = self.variables();
        let zero = f.constant::<X>(0);
        numbers.into_iter().for_each(|number| f.set(number, zero));
        if !floats.is_empty() {
            let zero = f.fmov_d_x(zero).cast::<D2>();
            floats.into_iter().for_each(|number| f.set(number, zero));
        }
    }

    /// Another one that starts like this.
    pub fn copy(&self, f: &mut Builder) -> Sum {
        let number = |f: &mut Builder, number: &Var<X>| {
            let number = f.get(*number);
            f.variable(number)
        };
        let float = |f: &mut Builder, number: &Var<D2>| {
            let number = f.get(*number);
            f.variable(number)
        };
        match self {
            Sum::Number(sum) => Sum::Number(number(f, sum)),
            Sum::Largest(sum) => Sum::Largest(number(f, sum)),
            Sum::Float(sum) => Sum::Float(float(f, sum)),
            Sum::Product(product) => Sum::Product(float(f, product)),
            Sum::Bits { bits, is_xor } => Sum::Bits { bits: number(f, bits), is_xor: *is_xor },
            Sum::Text { numbers, largest } => Sum::Text { numbers: numbers.each_ref().map(|sum| number(f, sum)), largest: *largest },
            Sum::Spread(count, floats) => Sum::Spread(number(f, count), floats.iter().map(|sum| float(f, sum)).collect()),
        }
    }

    fn variables(&self) -> (Vec<Var<X>>, Vec<Var<D2>>) {
        match self {
            Sum::Number(number) | Sum::Largest(number) | Sum::Bits { bits: number, .. } => (vec![*number], vec![]),
            Sum::Float(number) | Sum::Product(number) => (vec![], vec![*number]),
            Sum::Text { numbers, .. } => (numbers.to_vec(), vec![]),
            Sum::Spread(count, floats) => (vec![*count], floats.to_vec()),
        }
    }

    pub fn store(&self, f: &mut Builder, to: Var<P>, field: usize) {
        match self {
            Sum::Number(number) | Sum::Largest(number) | Sum::Bits { bits: number, .. } => f.str_x(number.fixed(), to, field * 8),
            Sum::Float(number) | Sum::Product(number) => f.str_d(number.fixed().cast::<D>(), to, field * 8),
            Sum::Text { numbers, .. } => numbers.iter().enumerate().for_each(|(i, number)| f.str_x(number.fixed(), to, (field + i) * 8)),
            Sum::Spread(count, floats) => {
                f.str_x(count.fixed(), to, field * 8);
                floats.iter().enumerate().for_each(|(i, number)| f.str_d(number.fixed().cast::<D>(), to, (field + 1 + i) * 8));
            }
        }
    }

    /// Starts again if a number is 1, and not if it's 0.
    fn restart(&self, f: &mut Builder, is_new: Val<X>) {
        let zero = f.constant::<X>(0);
        // Zeros if it starts again, and otherwise all bits.
        let mask = |f: &mut Builder| {
            let mask = f.sub_x_imm(is_new, 1);
            f.fmov_d_x(mask).cast::<D2>()
        };
        match self {
            Sum::Number(number) | Sum::Largest(number) | Sum::Bits { bits: number, .. } | Sum::Text { numbers: [_, _, number], .. } => {
                let kept = f.select_x(is_new, Cond::Eq, zero, number.fixed(), zero);
                f.set(*number, kept);
            }
            Sum::Float(number) | Sum::Product(number) => {
                let mask = mask(f);
                let kept = f.and(*number, mask);
                f.set(*number, kept);
            }
            Sum::Spread(count, floats) => {
                let mask = mask(f);
                // Without any values, it doesn't matter where distances start.
                for number in &floats[if floats.len() > 3 { 2 } else { 1 }..] {
                    let kept = f.and(*number, mask);
                    f.set(*number, kept);
                }
                let kept = f.select_x(is_new, Cond::Eq, zero, count.fixed(), zero);
                f.set(*count, kept);
            }
        }
    }

    /// See [`add_records`]. This can start new blocks.
    pub fn add(&self, f: &mut Builder, record: Var<P>, field: usize) {
        let load = |f: &mut Builder, i: usize| f.ldr_d(record, (field + i) * 8).cast::<D2>();
        match self {
            Sum::Number(number) => {
                let more = f.ldr_x(record, field * 8);
                let sum = f.add_x(*number, more);
                f.set(*number, sum);
            }
            Sum::Largest(number) => {
                let other = f.ldr_x(record, field * 8);
                let larger = f.select_x(other, Cond::Above, *number, other, number.fixed());
                f.set(*number, larger);
            }
            Sum::Float(number) => {
                let more = load(f, 0);
                let sum = f.fadd_2d(*number, more);
                f.set(*number, sum);
            }
            Sum::Product(number) => {
                let (more, one) = (load(f, 0), f.constant::<X>(1f64.to_bits()));
                let one = f.fmov_d_x(one).cast::<D2>();
                let (before, more) = (f.add_2d(*number, one), f.add_2d(more, one));
                let product = f.fmul_2d(before, more);
                let product = f.sub_2d(product, one);
                f.set(*number, product);
            }
            Sum::Bits { bits, is_xor } => {
                let more = f.ldr_x(record, field * 8);
                let both = if *is_xor { f.eor_x(*bits, more) } else { f.orr_x(*bits, more) };
                f.set(*bits, both);
            }
            Sum::Text { numbers, largest } => {
                let other = [0, 1, 2].map(|i| load_x(f, record, (field + i) * 8));
                let (better, done) = (f.label(), f.label());
                f.branch_zero(other[2], done);
                f.branch_zero(numbers[2], better);
                let order = compare_texts(f, [other[0], other[1]], [numbers[0], numbers[1]]);
                let expected = f.constant::<X>(if *largest { 1 } else { -1i64 as u64 });
                f.branch_x(order, Cond::Ne, expected, done);
                f.place(better);
                numbers.iter().zip(other).for_each(|(number, other)| f.set(*number, other.fixed()));
                f.place(done);
            }
            Sum::Spread(count, floats) => {
                let values = if floats.len() > 3 { 2 } else { 1 };
                let ((starts, sums), products) = (floats[..2 * values].split_at(values), &floats[2 * values..]);
                let (more, zero) = (f.ldr_x(record, field * 8), f.constant::<X>(0));
                // As in `merge_spreads`, but with masks instead of conditions.
                let [is_first, is_empty] = [count.fixed(), more].map(|count| {
                    let is_zero = f.compare_x(count, Cond::Eq, zero);
                    let mask = f.sub_x(zero, is_zero);
                    f.fmov_d_x(mask).cast::<D2>()
                });
                let weight = f.scvtf_d(more).cast::<D2>();
                let (mut other_sums, mut distances, mut moved) = (vec![], vec![], vec![]);
                for (value, start) in starts.iter().enumerate() {
                    let other = load(f, 1 + value);
                    let from = f.select(is_first, other, start.fixed());
                    let other = f.select(is_empty, from, other);
                    distances.push(f.fsub_2d(other, from));
                    moved.push(f.fmul_2d(weight, distances[value]));
                    other_sums.push(load(f, 1 + values + value));
                    f.set(*start, from);
                }
                for ((sum, other), moved) in sums.iter().zip(&other_sums).zip(&moved) {
                    let new = f.fadd_2d(*sum, *other);
                    let new = f.fadd_2d(new, *moved);
                    f.set(*sum, new);
                }
                for ((number, product), &(a, b)) in products.iter().enumerate().zip(products_of(values > 1)) {
                    let change = change_of_product(f, [other_sums[a], other_sums[b]], [moved[a], moved[b]], [distances[a], distances[b]], a == b);
                    let other = load(f, 1 + 2 * values + number);
                    let new = f.fadd_2d(*product, other);
                    let new = f.fadd_2d(new, change);
                    f.set(*product, new);
                }
                let new_count = f.add_x(*count, more);
                f.set(*count, new_count);
            }
        }
    }
}

fn float(f: &mut Builder, from: Var<P>, field: usize) -> Var<D2> {
    let number = f.ldr_d(from, field * 8).cast();
    f.variable(number)
}

fn add_up(fields: &[AddedUp], writes: bool) -> Function {
    let mut f = Builder::new();
    let (record, left, state) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let done = f.label();
    f.branch_zero(left, done);
    let number = f.ldr_x(state, offset_of!(WindowState, first));
    let flags = f.ldr_p(state, offset_of!(WindowState, flags));
    let flags = f.add_p(flags, number);
    let flags = f.variable(flags);
    let before = load_p(&mut f, state, offset_of!(WindowState, before));
    // The others belong to the one before them.
    let sums: Vec<(usize, Sum)> = fields.iter().enumerate().filter(|(_, field)| !matches!(field.merge, Merge::Rest | Merge::OfSpread)).map(|(field, running)| (field, Sum::load(&mut f, running.merge, before, field))).collect();
    let starts_again = fields.iter().any(|field| field.level.is_some());

    let start = f.place_here();
    let flag = starts_again.then(|| {
        let flag = f.ldrb(flags, 0);
        f.variable(flag)
    });
    for (field, sum) in &sums {
        if let Some((level, flag)) = fields[*field].level.zip(flag) {
            let is_new = f.ubfx_x(flag, bit(level));
            sum.restart(&mut f, is_new);
        }
        sum.add(&mut f, record, *field);
        if writes {
            sum.store(&mut f, record, *field);
        }
    }
    next(&mut f, &[(record, fields.len() * 8), (flags, 1)], left, start);
    sums.iter().for_each(|(field, sum)| sum.store(&mut f, before, *field));
    f.place(done);
    let ok = f.constant(0);
    f.ret(ok);
    f.finish()
}
